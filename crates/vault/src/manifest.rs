//! The manifest (PROTOCOL.md, "Manifest"): what every file of the vault should be, so that whoever holds the storage
//! (a NAS, a network share) cannot swap, cut, add or roll back files without the vault noticing.
//!
//! For each file it records its random id and its size. A file rewritten in place (the catalogue, its WAL) is also
//! *tracked*: the list of its blocks' nonces, which change on every write, is kept in memory while the vault is
//! mounted and summed into the manifest, so an older version of the file, or of any one of its blocks, is refused.
//! Photos and videos are written once: their id and size are enough, and they are not read whole to be checked.
//!
//! The manifest carries a counter that grows with every save. The last value seen is kept on this machine's own disk
//! (the anchor), which the storage cannot touch: a manifest older than the anchor is a rollback and is refused.

use crate::content::{cipher_size, Content, Nonce, Sealed, BLOCK};
use crate::{random, Error, Result, Vault};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

pub const MANIFEST: &str = "manifest.cleanroom";
const MAGIC: &[u8; 4] = b"CRM1";
/// Files larger than this are never tracked block by block (their nonce list would take too much memory).
const TRACK_MAX: u64 = 1 << 30;

/// What one file should be.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The file's random id, in hex; empty for an empty file (it has no header yet).
    pub id: String,
    /// Plaintext size.
    pub size: u64,
    /// For a tracked file: SHA-256 of its id, block count and block nonces, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    counter: u64,
    /// False while mounted: a manifest found unclean means the last session did not end (a crash, a power cut).
    clean: bool,
    /// True once every file of the vault is listed: an unknown file is then refused.
    complete: bool,
    files: BTreeMap<String, Entry>,
}

struct Inner {
    stored: Stored,
    dirty: bool,
    /// Checked this session: the in-memory entry is the truth from then on.
    verified: HashSet<String>,
    /// Nonce lists of the tracked files checked this session.
    tracked: HashMap<String, Arc<RwLock<Vec<Nonce>>>>,
}

/// The manifest of a mounted vault.
pub struct Manifest {
    root: PathBuf,
    data: PathBuf,
    key: zeroize::Zeroizing<[u8; 32]>,
    volume_id: [u8; 16],
    /// The last session did not end cleanly: differences are recorded and reported, not refused, since a crash
    /// cannot be told from a rollback.
    lenient: bool,
    inner: Mutex<Inner>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_id(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn state(id: &[u8; 16], nonces: &[Nonce]) -> String {
    let mut hash = Sha256::new();
    hash.update(id);
    hash.update((nonces.len() as u64).to_be_bytes());
    for nonce in nonces {
        hash.update(nonce);
    }
    hex(&hash.finalize())
}

/// Where this machine keeps the last manifest counter of each vault: `$CLEANROOM_VAULT_ANCHORS`, or
/// `$XDG_STATE_HOME/cleanroom/vaults`, or `~/.local/state/cleanroom/vaults`.
fn anchors() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLEANROOM_VAULT_ANCHORS") {
        return PathBuf::from(dir);
    }
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local").join("state")
    });
    state.join("cleanroom").join("vaults")
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("new-{}", hex(&random::<4>())));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

impl Manifest {
    /// Opens the vault's manifest, refusing a rolled-back one, and marks the session as started. A vault without a
    /// manifest (a new one, or one made before manifests) gets one listing every file it holds.
    pub fn open(vault: &Vault) -> Result<Manifest> {
        let volume_id = vault.volume_id()?;
        let seen: Option<u64> =
            fs::read_to_string(anchors().join(hex(&volume_id))).ok().and_then(|s| s.trim().parse().ok());
        let accept_rollback = std::env::var_os("CLEANROOM_VAULT_ACCEPT_ROLLBACK").is_some_and(|v| v == "1");
        let mut manifest = Manifest {
            root: vault.root().to_path_buf(),
            data: vault.data(),
            key: zeroize::Zeroizing::new(*vault.manifest_key()),
            volume_id,
            lenient: false,
            inner: Mutex::new(Inner {
                stored: Stored::default(),
                dirty: false,
                verified: HashSet::new(),
                tracked: HashMap::new(),
            }),
        };
        let stored = match fs::read(manifest.root.join(MANIFEST)) {
            Ok(bytes) => manifest.decrypt(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if seen.is_some() && !accept_rollback {
                    return Err(Error::Tampered("manifest (removed from the storage)"));
                }
                let mut fresh = Stored { counter: seen.unwrap_or(0), clean: true, ..Stored::default() };
                manifest.list_everything(vault, &mut fresh.files)?;
                fresh.complete = true;
                fresh
            }
            Err(e) => return Err(e.into()),
        };
        if seen.is_some_and(|seen| stored.counter < seen) && !accept_rollback {
            return Err(Error::Tampered("vault (the storage served an older state than this machine last saw)"));
        }
        manifest.lenient = !stored.clean;
        if manifest.lenient {
            eprintln!("cleanroom vault: the last session did not end cleanly; differences found are recorded");
        }
        manifest.inner.get_mut().unwrap().stored = stored;
        manifest.save(false)?;
        Ok(manifest)
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(Key::from_slice(&*self.key))
    }

    fn ad(&self) -> Vec<u8> {
        [b"cleanroom-vault-1 manifest".as_slice(), &self.volume_id].concat()
    }

    fn decrypt(&self, bytes: &[u8]) -> Result<Stored> {
        if bytes.len() < 4 + 24 + 16 || &bytes[..4] != MAGIC {
            return Err(Error::Tampered("manifest"));
        }
        let (nonce, body) = bytes[4..].split_at(24);
        let plain = zeroize::Zeroizing::new(
            self.cipher()
                .decrypt(XNonce::from_slice(nonce), Payload { msg: body, aad: &self.ad() })
                .map_err(|_| Error::Tampered("manifest"))?,
        );
        serde_json::from_slice(&plain).map_err(|_| Error::Tampered("manifest"))
    }

    /// Lists every file of a vault made before manifests: its id and size, read from its header.
    fn list_everything(&self, vault: &Vault, files: &mut BTreeMap<String, Entry>) -> Result<()> {
        let mut dirs = vec![self.data.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if crate::names::is_internal(&name) || name.ends_with(crate::names::LONG_NAME) {
                    continue;
                }
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    dirs.push(path);
                } else if kind.is_file() {
                    let file = File::open(&path)?;
                    let content = vault.content(&file);
                    let size = content.len()?;
                    let id = if size == 0 { String::new() } else { hex(&content.id()?) };
                    files.insert(self.key_of(&path), Entry { id, size, state: None });
                }
            }
        }
        Ok(())
    }

    /// The manifest's name for a stored path: relative to `data/`.
    fn key_of(&self, path: &Path) -> String {
        path.strip_prefix(&self.data).unwrap_or(path).to_string_lossy().into_owned()
    }

    /// Writes the manifest (counter + 1), then the anchor. `clean` marks the end of the session.
    pub fn save(&self, clean: bool) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        // The tracked files' states, from their nonce lists in memory.
        let states: Vec<(String, String)> = inner
            .tracked
            .iter()
            .filter_map(|(key, nonces)| {
                let id = decode_id(&inner.stored.files.get(key)?.id)?;
                Some((key.clone(), state(&id, &nonces.read().unwrap())))
            })
            .collect();
        for (key, state) in states {
            if let Some(entry) = inner.stored.files.get_mut(&key) {
                entry.state = Some(state);
            }
        }
        inner.stored.counter += 1;
        inner.stored.clean = clean;
        let plain = zeroize::Zeroizing::new(serde_json::to_vec(&inner.stored).expect("a manifest serialises"));
        let nonce: [u8; 24] = random();
        let sealed = self
            .cipher()
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: &plain, aad: &self.ad() })
            .expect("a manifest encrypts");
        write_atomically(&self.root.join(MANIFEST), &[MAGIC.as_slice(), &nonce, &sealed].concat())?;
        // Only once the manifest is safely written: the anchor never runs ahead of what the storage holds.
        let anchors = anchors();
        fs::create_dir_all(&anchors)?;
        write_atomically(&anchors.join(hex(&self.volume_id)), inner.stored.counter.to_string().as_bytes())?;
        inner.dirty = false;
        Ok(())
    }

    /// Whether something changed since the last save.
    pub fn dirty(&self) -> bool {
        self.inner.lock().unwrap().dirty
    }

    /// Checks a file being opened against its entry, the first time this session: its id and size, and for a
    /// tracked file the nonce of every block. Refuses a file that is not what the vault last wrote.
    pub fn check(&self, path: &Path, content: &Content) -> Result<()> {
        let key = self.key_of(path);
        let (entry, complete) = {
            let inner = self.inner.lock().unwrap();
            if inner.verified.contains(&key) {
                return Ok(());
            }
            (inner.stored.files.get(&key).cloned(), inner.stored.complete)
        };
        let size = content.len()?;
        let id = if size == 0 { None } else { Some(content.id()?) };
        let found = Entry { id: id.map(|id| hex(&id)).unwrap_or_default(), size, state: None };
        let mut problem = match &entry {
            None if complete => Some("a file the vault did not write"),
            None => None,
            Some(expected) if expected.id != found.id => Some("a file swapped for another"),
            Some(expected) if expected.size != found.size => Some("a file cut, or replaced by another version"),
            Some(_) => None,
        };
        let tracked = entry.as_ref().is_some_and(|e| e.state.is_some());
        let mut nonces = None;
        if tracked {
            let list = match id {
                Some(_) => content.nonces()?,
                None => Vec::new(),
            };
            let expected = entry.as_ref().and_then(|e| e.state.as_deref()).unwrap_or_default();
            if problem.is_none() && id.is_some_and(|id| state(&id, &list) != expected) {
                problem = Some("an older version of a file");
            }
            nonces = Some(list);
        }
        if let Some(problem) = problem {
            if !self.lenient {
                eprintln!("cleanroom vault: refused {key}: {problem}");
                return Err(Error::Tampered(problem));
            }
            eprintln!("cleanroom vault: {key} differs from the manifest ({problem}); recorded as it is now");
        }
        let mut inner = self.inner.lock().unwrap();
        if problem.is_some() || entry.is_none() {
            let state = entry.and_then(|e| e.state);
            inner.stored.files.insert(key.clone(), Entry { state, ..found });
            inner.dirty = true;
        }
        if let Some(list) = nonces {
            inner.tracked.insert(key.clone(), Arc::new(RwLock::new(list)));
        }
        inner.verified.insert(key);
        Ok(())
    }

    /// The nonce list of a tracked file checked this session, which every block read must match.
    pub fn tracked(&self, path: &Path) -> Option<Arc<RwLock<Vec<Nonce>>>> {
        self.inner.lock().unwrap().tracked.get(&self.key_of(path)).cloned()
    }

    /// A new, empty file.
    pub fn created(&self, path: &Path) {
        let key = self.key_of(path);
        let mut inner = self.inner.lock().unwrap();
        inner.stored.files.insert(key.clone(), Entry::default());
        inner.tracked.remove(&key);
        inner.verified.insert(key);
        inner.dirty = true;
    }

    /// After a write or a truncate that took a file from `old` to `size` bytes and sealed `sealed`. A file rewritten
    /// in place (not only appended to) becomes tracked. Reads nothing from the storage unless the file just got its
    /// id or becomes tracked: on a network share every read is a round trip.
    pub fn changed(&self, path: &Path, content: &Content, old: u64, size: u64, sealed: &Sealed) -> Result<()> {
        let key = self.key_of(path);
        let known = self.inner.lock().unwrap().stored.files.get(&key).map(|e| e.id.clone()).filter(|id| !id.is_empty());
        let id = match (size, known) {
            (0, _) => String::new(),
            (_, Some(id)) => id,
            (_, None) => hex(&content.id()?),
        };
        // Rewritten: cut, or a block that was full before the write sealed again. Appending (which may reseal the
        // last, partial block) is not.
        let rewritten = size < old || sealed.iter().any(|(index, _)| *index < old / BLOCK);
        let trackable = size <= TRACK_MAX;
        let list = match self.tracked(path) {
            Some(list) if trackable => {
                let mut nonces = list.write().unwrap();
                nonces.resize(size.div_ceil(BLOCK) as usize, [0; 24]);
                for (index, nonce) in sealed {
                    if let Some(slot) = nonces.get_mut(*index as usize) {
                        *slot = *nonce;
                    }
                }
                drop(nonces);
                Some(list)
            }
            // Becomes tracked: its blocks are all current right after this write.
            None if rewritten && trackable => Some(Arc::new(RwLock::new(content.nonces()?))),
            _ => None,
        };
        let mut inner = self.inner.lock().unwrap();
        match &list {
            Some(list) => {
                inner.tracked.insert(key.clone(), list.clone());
            }
            None => {
                inner.tracked.remove(&key);
            }
        }
        let entry = inner.stored.files.entry(key.clone()).or_default();
        entry.id = id;
        entry.size = size;
        // A tracked file's state is computed from its nonce list when the manifest is saved.
        entry.state = list.is_some().then(String::new);
        inner.verified.insert(key);
        inner.dirty = true;
        Ok(())
    }

    /// A file or a directory (and everything under it) moved; whatever was at `to` is replaced.
    pub fn renamed(&self, from: &Path, to: &Path) {
        let (from, to) = (self.key_of(from), self.key_of(to));
        let under = |key: &str| key == from || key.starts_with(&format!("{from}/"));
        let moved = |key: &str| format!("{to}{}", &key[from.len()..]);
        let mut inner = self.inner.lock().unwrap();
        inner.stored.files.remove(&to);
        inner.tracked.remove(&to);
        let keys: Vec<String> = inner.stored.files.keys().filter(|k| under(k)).cloned().collect();
        for key in keys {
            let entry = inner.stored.files.remove(&key).expect("listed");
            inner.stored.files.insert(moved(&key), entry);
        }
        let keys: Vec<String> = inner.tracked.keys().filter(|k| under(k)).cloned().collect();
        for key in keys {
            let list = inner.tracked.remove(&key).expect("listed");
            inner.tracked.insert(moved(&key), list);
        }
        let keys: Vec<String> = inner.verified.iter().filter(|k| under(k)).cloned().collect();
        for key in keys {
            inner.verified.remove(&key);
            inner.verified.insert(moved(&key));
        }
        inner.dirty = true;
    }

    /// A file deleted.
    pub fn removed(&self, path: &Path) {
        let key = self.key_of(path);
        let mut inner = self.inner.lock().unwrap();
        inner.stored.files.remove(&key);
        inner.tracked.remove(&key);
        inner.verified.remove(&key);
        inner.dirty = true;
    }

    /// Files listed that are gone, or whose stored size no longer matches, found with one `stat` each: checked after
    /// mounting, to report early what opening them would refuse.
    pub fn missing_or_resized(&self) -> Vec<String> {
        let files: Vec<(String, u64)> =
            self.inner.lock().unwrap().stored.files.iter().map(|(k, e)| (k.clone(), e.size)).collect();
        files
            .into_iter()
            .filter(|(key, size)| fs::metadata(self.data.join(key)).map_or(true, |m| m.len() != cipher_size(*size)))
            .map(|(key, _)| key)
            .collect()
    }
}
