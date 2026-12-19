//! The plaintext view of a vault, as a FUSE file system. Plaintext only exists in the requests and replies that
//! go through the kernel, and in the kernel's page cache: never in a file.

use crate::lease::Lease;
use crate::manifest::Manifest;
use crate::{names, new_diriv, read_diriv, Vault};
use fuser::{
    AccessFlags, BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, MountOption, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, SessionACL, TimeOrNow,
    WriteFlags,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(1);

static WRITE_REQUESTS: AtomicU64 = AtomicU64::new(0);

/// How many write requests the kernel sent this process's mounts, to check that small writes are gathered.
pub fn write_requests() -> u64 {
    WRITE_REQUESTS.load(Ordering::Relaxed)
}

type Reply<T> = std::result::Result<T, Errno>;

fn io<T>(result: std::io::Result<T>) -> Reply<T> {
    result.map_err(Errno::from)
}

fn vault<T>(result: crate::Result<T>) -> Reply<T> {
    result.map_err(|e| Errno::from_i32(e.errno()))
}

struct Inodes {
    paths: HashMap<u64, PathBuf>,
    ids: HashMap<PathBuf, u64>,
    next: u64,
}

struct Handle {
    file: File,
    ino: u64,
}

/// A child entry: its encrypted name and where it is stored.
struct Child {
    stored: PathBuf,
    /// The `.name` file of a long name.
    long: Option<(PathBuf, String)>,
}

pub struct VaultFs {
    vault: Arc<Vault>,
    inodes: Mutex<Inodes>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    next_handle: AtomicU64,
    /// Readers share, writers are alone: a block is never read while it is being rewritten.
    locks: Mutex<HashMap<u64, Arc<RwLock<()>>>>,
    ivs: Mutex<HashMap<PathBuf, [u8; 16]>>,
    /// What each file should be: checked on open, kept up to date on every change.
    manifest: Arc<Manifest>,
    /// Set when another machine took the vault's lease: the mount is then read-only.
    lost: Arc<AtomicBool>,
}

impl VaultFs {
    pub fn new(vault: Arc<Vault>, manifest: Arc<Manifest>, lost: Arc<AtomicBool>) -> VaultFs {
        let root = vault.data();
        let inodes = Inodes {
            paths: HashMap::from([(INodeNo::ROOT.0, root.clone())]),
            ids: HashMap::from([(root, INodeNo::ROOT.0)]),
            next: 2,
        };
        VaultFs {
            vault,
            inodes: Mutex::new(inodes),
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            locks: Mutex::new(HashMap::new()),
            ivs: Mutex::new(HashMap::new()),
            manifest,
            lost,
        }
    }

    /// Changes are refused once another machine holds the vault.
    fn writable(&self) -> Reply<()> {
        if self.lost.load(Ordering::SeqCst) { Err(Errno::EROFS) } else { Ok(()) }
    }

    fn path(&self, ino: INodeNo) -> Reply<PathBuf> {
        self.inodes.lock().unwrap().paths.get(&ino.0).cloned().ok_or(Errno::ENOENT)
    }

    fn ino(&self, path: &Path) -> u64 {
        let mut inodes = self.inodes.lock().unwrap();
        if let Some(ino) = inodes.ids.get(path) {
            return *ino;
        }
        let ino = inodes.next;
        inodes.next += 1;
        inodes.paths.insert(ino, path.to_path_buf());
        inodes.ids.insert(path.to_path_buf(), ino);
        ino
    }

    fn lock(&self, ino: u64) -> Arc<RwLock<()>> {
        self.locks.lock().unwrap().entry(ino).or_default().clone()
    }

    fn diriv(&self, dir: &Path) -> Reply<[u8; 16]> {
        if let Some(iv) = self.ivs.lock().unwrap().get(dir) {
            return Ok(*iv);
        }
        let iv = vault(read_diriv(dir))?;
        self.ivs.lock().unwrap().insert(dir.to_path_buf(), iv);
        Ok(iv)
    }

    fn child(&self, parent: INodeNo, name: &OsStr) -> Reply<Child> {
        let dir = self.path(parent)?;
        let name = name.to_str().ok_or(Errno::from_i32(libc::EILSEQ))?;
        let encoded = self.vault.encrypt_name(&self.diriv(&dir)?, name);
        let (stored, long) = names::on_disk(&encoded);
        let stored = dir.join(stored);
        let long = long.then(|| (PathBuf::from(format!("{}{}", stored.display(), names::LONG_NAME)), encoded));
        Ok(Child { stored, long })
    }

    fn write_long_name(child: &Child) -> Reply<()> {
        if let Some((path, encoded)) = &child.long {
            io(fs::write(path, encoded))?;
        }
        Ok(())
    }

    fn remove_long_name(child: &Child) {
        if let Some((path, _)) = &child.long {
            let _ = fs::remove_file(path);
        }
    }

    fn attr(&self, ino: u64, path: &Path) -> Reply<FileAttr> {
        let meta = io(fs::symlink_metadata(path))?;
        let kind = if meta.is_dir() { FileType::Directory } else if meta.is_file() { FileType::RegularFile } else { return Err(Errno::EIO) };
        let size = if meta.is_file() { vault(crate::content::plain_size(meta.len()))? } else { meta.len() };
        let time = |secs: i64, nanos: i64| {
            if secs >= 0 {
                UNIX_EPOCH + Duration::new(secs as u64, nanos as u32)
            } else {
                UNIX_EPOCH
            }
        };
        Ok(FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: meta.blocks(),
            atime: time(meta.atime(), meta.atime_nsec()),
            mtime: time(meta.mtime(), meta.mtime_nsec()),
            ctime: time(meta.ctime(), meta.ctime_nsec()),
            crtime: time(meta.mtime(), meta.mtime_nsec()),
            kind,
            perm: (meta.mode() & 0o7777) as u16,
            nlink: meta.nlink() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    fn handle(&self, fh: FileHandle) -> Reply<Arc<Handle>> {
        self.handles.lock().unwrap().get(&fh.0).cloned().ok_or(Errno::EBADF)
    }

    fn add_handle(&self, file: File, ino: u64) -> u64 {
        let fh = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles.lock().unwrap().insert(fh, Arc::new(Handle { file, ino }));
        fh
    }

    /// The decrypted name of a stored entry, or `None` for the vault's own files and undecryptable entries.
    fn plain_name(&self, dir: &Path, iv: &[u8; 16], stored: &str) -> Option<String> {
        if names::is_internal(stored) {
            return None;
        }
        let encoded = if stored.starts_with(names::LONG) {
            fs::read_to_string(dir.join(format!("{stored}{}", names::LONG_NAME))).ok()?
        } else {
            stored.to_string()
        };
        self.vault.decrypt_name(iv, &encoded).ok()
    }

    fn is_empty_dir(path: &Path) -> Reply<bool> {
        Ok(io(fs::read_dir(path))?.filter_map(|e| e.ok()).all(|e| e.file_name() == names::DIRIV))
    }

    /// After a rename, every known path under `from` moves to `to`.
    fn moved(&self, from: &Path, to: &Path) {
        let mut inodes = self.inodes.lock().unwrap();
        let mut changed = Vec::new();
        for (ino, path) in &inodes.paths {
            if let Ok(rest) = path.strip_prefix(from) {
                changed.push((*ino, path.clone(), if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) }));
            }
        }
        if let Some(old) = inodes.ids.remove(to) {
            inodes.paths.remove(&old);
        }
        for (ino, old, new) in changed {
            inodes.ids.remove(&old);
            inodes.ids.insert(new.clone(), ino);
            inodes.paths.insert(ino, new);
        }
        let mut ivs = self.ivs.lock().unwrap();
        ivs.retain(|path, _| !path.starts_with(from));
    }

    fn forget_path(&self, path: &Path) {
        let mut inodes = self.inodes.lock().unwrap();
        if let Some(ino) = inodes.ids.remove(path) {
            inodes.paths.remove(&ino);
        }
        self.ivs.lock().unwrap().remove(path);
    }
}

fn system_time(time: TimeOrNow) -> SystemTime {
    match time {
        TimeOrNow::SpecificTime(time) => time,
        TimeOrNow::Now => SystemTime::now(),
    }
}

impl Filesystem for VaultFs {
    /// Requests of up to 1 MiB (writes, reads, read-ahead) where the kernel allows it, instead of 128 KiB: on a
    /// network share every request to the storage is a round trip.
    ///
    /// And the kernel's write-back cache: small writes (SQLite's 4 KiB pages) gather in the page cache, which
    /// sends them in large, page-aligned requests when it flushes (on `fsync`, `close`, or under memory pressure)
    /// instead of one request each. Plaintext was already in the page cache for reads; `fsync` still waits for
    /// the data to be on the storage. `CLEANROOM_VAULT_WRITEBACK=0` turns it off.
    fn init(&mut self, _req: &Request, config: &mut fuser::KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(fuser::InitFlags::FUSE_MAX_PAGES | fuser::InitFlags::FUSE_BIG_WRITES);
        if std::env::var_os("CLEANROOM_VAULT_WRITEBACK").is_none_or(|v| v != "0") {
            let _ = config.add_capabilities(fuser::InitFlags::FUSE_WRITEBACK_CACHE);
        }
        let _ = config.set_max_write(1 << 20);
        if let Err(nearest) = config.set_max_readahead(1 << 20) {
            let _ = config.set_max_readahead(nearest);
        }
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = (|| {
            let child = self.child(parent, name)?;
            if fs::symlink_metadata(&child.stored).is_err() {
                return Err(Errno::ENOENT);
            }
            let ino = self.ino(&child.stored);
            self.attr(ino, &child.stored)
        })();
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.path(ino).and_then(|path| self.attr(ino.0, &path)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(&self, _req: &Request, ino: INodeNo, mode: Option<u32>, uid: Option<u32>, gid: Option<u32>,
               size: Option<u64>, atime: Option<TimeOrNow>, mtime: Option<TimeOrNow>, _ctime: Option<SystemTime>,
               fh: Option<FileHandle>, _crtime: Option<SystemTime>, _chgtime: Option<SystemTime>,
               _bkuptime: Option<SystemTime>, _flags: Option<fuser::BsdFileFlags>, _kill_suid_gid: bool,
               reply: ReplyAttr) {
        let result = (|| {
            let path = self.path(ino)?;
            let meta = io(fs::symlink_metadata(&path))?;
            if uid.is_some_and(|u| u != meta.uid()) || gid.is_some_and(|g| g != meta.gid()) {
                return Err(Errno::EPERM);
            }
            if let Some(mode) = mode {
                io(fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o7777)))?;
            }
            if let Some(size) = size {
                self.writable()?;
                let lock = self.lock(ino.0);
                let _guard = lock.write().unwrap();
                let opened;
                let file = match fh.map(|fh| self.handle(fh)) {
                    Some(Ok(handle)) => &handle.file.try_clone().map_err(Errno::from)?,
                    _ => {
                        opened = io(OpenOptions::new().read(true).write(true).open(&path))?;
                        &opened
                    }
                };
                let content = self.vault.content(file);
                let old = vault(content.len())?;
                let sealed = vault(content.truncate(size))?;
                vault(self.manifest.changed(&path, &content, old, size, &sealed))?;
            }
            if atime.is_some() || mtime.is_some() {
                let mut times = fs::FileTimes::new();
                if let Some(atime) = atime {
                    times = times.set_accessed(system_time(atime));
                }
                if let Some(mtime) = mtime {
                    times = times.set_modified(system_time(mtime));
                }
                io(io(File::open(&path))?.set_times(times))?;
            }
            self.attr(ino.0, &path)
        })();
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, umask: u32, _owner: fuser::Owner,
             reply: ReplyEntry) {
        let result = (|| {
            self.writable()?;
            let child = self.child(parent, name)?;
            if fs::symlink_metadata(&child.stored).is_ok() {
                return Err(Errno::EEXIST);
            }
            Self::write_long_name(&child)?;
            io(fs::DirBuilder::new().mode(mode & !umask & 0o7777).create(&child.stored))?;
            if let Err(e) = new_diriv(&child.stored) {
                let _ = fs::remove_dir(&child.stored);
                Self::remove_long_name(&child);
                return vault(Err(e));
            }
            let ino = self.ino(&child.stored);
            self.attr(ino, &child.stored)
        })();
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = (|| {
            let child = self.child(parent, name)?;
            let meta = io(fs::symlink_metadata(&child.stored))?;
            if meta.is_dir() {
                return Err(Errno::EISDIR);
            }
            self.writable()?;
            io(fs::remove_file(&child.stored))?;
            Self::remove_long_name(&child);
            self.manifest.removed(&child.stored);
            self.forget_path(&child.stored);
            Ok(())
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = (|| {
            let child = self.child(parent, name)?;
            if !io(fs::symlink_metadata(&child.stored))?.is_dir() {
                return Err(Errno::ENOTDIR);
            }
            if !Self::is_empty_dir(&child.stored)? {
                return Err(Errno::ENOTEMPTY);
            }
            self.writable()?;
            let _ = fs::remove_file(child.stored.join(names::DIRIV));
            io(fs::remove_dir(&child.stored))?;
            Self::remove_long_name(&child);
            self.forget_path(&child.stored);
            Ok(())
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(&self, _req: &Request, parent: INodeNo, name: &OsStr, newparent: INodeNo, newname: &OsStr,
              flags: RenameFlags, _owner: Option<fuser::Owner>, reply: ReplyEmpty) {
        let result = (|| {
            if flags.contains(RenameFlags::RENAME_EXCHANGE) || flags.contains(RenameFlags::RENAME_WHITEOUT) {
                return Err(Errno::EINVAL);
            }
            self.writable()?;
            let from = self.child(parent, name)?;
            let to = self.child(newparent, newname)?;
            let source = io(fs::symlink_metadata(&from.stored))?;
            if let Ok(target) = fs::symlink_metadata(&to.stored) {
                if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                    return Err(Errno::EEXIST);
                }
                match (source.is_dir(), target.is_dir()) {
                    (true, false) => return Err(Errno::ENOTDIR),
                    (false, true) => return Err(Errno::EISDIR),
                    (true, true) => {
                        if !Self::is_empty_dir(&to.stored)? {
                            return Err(Errno::ENOTEMPTY);
                        }
                        let _ = fs::remove_file(to.stored.join(names::DIRIV));
                    }
                    (false, false) => {}
                }
            }
            Self::write_long_name(&to)?;
            io(fs::rename(&from.stored, &to.stored))?;
            if from.long.as_ref().map(|l| &l.0) != to.long.as_ref().map(|l| &l.0) {
                Self::remove_long_name(&from);
            }
            self.manifest.renamed(&from.stored, &to.stored);
            self.moved(&from.stored, &to.stored);
            Ok(())
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        let result = (|| {
            let path = self.path(ino)?;
            // Writing a block means reading the rest of it, so writers also read.
            let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
            if write {
                self.writable()?;
            }
            let file = io(OpenOptions::new().read(true).write(write).open(&path))?;
            // A file that is not what the vault last wrote (swapped, cut, rolled back) is not opened.
            {
                let lock = self.lock(ino.0);
                let _guard = lock.read().unwrap();
                vault(self.manifest.check(&path, &self.vault.content(&file)))?;
            }
            Ok(self.add_handle(file, ino.0))
        })();
        match result {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, umask: u32, _flags: i32,
              _kill_suid_gid: bool, _owner: fuser::Owner, reply: ReplyCreate) {
        let result = (|| {
            self.writable()?;
            let child = self.child(parent, name)?;
            Self::write_long_name(&child)?;
            let file = io(OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(mode & !umask & 0o7777)
                .open(&child.stored))?;
            self.manifest.created(&child.stored);
            let ino = self.ino(&child.stored);
            let attr = self.attr(ino, &child.stored)?;
            Ok((attr, self.add_handle(file, ino)))
        })();
        match result {
            Ok((attr, fh)) => reply.created(&TTL, &attr, Generation(0), FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    fn read(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, size: u32, _flags: OpenFlags,
            _lock_owner: Option<LockOwner>, reply: ReplyData) {
        let result = (|| {
            let handle = self.handle(fh)?;
            let lock = self.lock(handle.ino);
            let _guard = lock.read().unwrap();
            let content = self.vault.content(&handle.file);
            // A tracked file's blocks must be the versions last written, even mid-session.
            match self.manifest.tracked(&self.path(INodeNo(handle.ino))?) {
                Some(nonces) => vault(content.read_expecting(offset, size as usize, Some(&nonces.read().unwrap()))),
                None => vault(content.read(offset, size as usize)),
            }
        })();
        match result {
            Ok(mut data) => {
                reply.data(&data);
                zeroize::Zeroize::zeroize(&mut data);
            }
            Err(e) => reply.error(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, data: &[u8], _write_flags: WriteFlags,
             _flags: OpenFlags, _lock_owner: Option<LockOwner>, reply: ReplyWrite) {
        WRITE_REQUESTS.fetch_add(1, Ordering::Relaxed);
        let result = (|| {
            self.writable()?;
            let handle = self.handle(fh)?;
            let lock = self.lock(handle.ino);
            let _guard = lock.write().unwrap();
            let content = self.vault.content(&handle.file);
            let old = vault(content.len())?;
            let sealed = vault(content.write(offset, data))?;
            let size = old.max(offset + data.len() as u64);
            vault(self.manifest.changed(&self.path(INodeNo(handle.ino))?, &content, old, size, &sealed))
        })();
        match result {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        }
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags,
               _lock_owner: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        self.handles.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, datasync: bool, reply: ReplyEmpty) {
        let result = self.handle(fh).and_then(|h| io(if datasync { h.file.sync_data() } else { h.file.sync_all() }));
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let result = (|| {
            let dir = self.path(ino)?;
            let iv = self.diriv(&dir)?;
            let mut entries: Vec<(u64, FileType, String)> = vec![
                (ino.0, FileType::Directory, ".".into()),
                (ino.0, FileType::Directory, "..".into()),
            ];
            let mut stored: Vec<_> = io(fs::read_dir(&dir))?.filter_map(|e| e.ok()).collect();
            stored.sort_by_key(|e| e.file_name());
            for entry in stored {
                let Some(file_name) = entry.file_name().to_str().map(str::to_string) else { continue };
                let Some(name) = self.plain_name(&dir, &iv, &file_name) else { continue };
                let Ok(kind) = entry.file_type() else { continue };
                let kind = if kind.is_dir() { FileType::Directory } else { FileType::RegularFile };
                entries.push((self.ino(&entry.path()), kind, name));
            }
            Ok(entries)
        })();
        match result {
            Ok(entries) => {
                for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
                    if reply.add(INodeNo(ino), (i + 1) as u64, kind, name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(e),
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let path = std::ffi::CString::new(self.vault.data().as_os_str().as_encoded_bytes()).unwrap_or_default();
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
            return reply.error(Errno::EIO);
        }
        reply.statfs(stat.f_blocks, stat.f_bfree, stat.f_bavail, stat.f_files, stat.f_ffree, stat.f_bsize as u32,
                     175, stat.f_frsize as u32);
    }

    fn access(&self, _req: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        match self.path(ino) {
            Ok(_) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}

/// What [`Mounted::import_sealed`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub imported: usize,
    pub rejected: usize,
}

/// A mounted vault. Dropping it unmounts.
pub struct Mounted {
    session: Option<BackgroundSession>,
    vault: Arc<Vault>,
    mountpoint: PathBuf,
    manifest: Arc<Manifest>,
    lease: Option<Lease>,
    lost: Arc<AtomicBool>,
    /// Stops the thread that saves the manifest every few seconds.
    saver: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
}

impl Mounted {
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    /// After the session ended: the last save of the manifest, marked clean, then the lease is given back.
    fn finish(&mut self) -> std::io::Result<()> {
        if let Some((stop, thread)) = self.saver.take() {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
        }
        let Some(lease) = self.lease.take() else { return Ok(()) };
        let saved = if self.lost.load(Ordering::SeqCst) {
            Ok(())
        } else {
            self.manifest.save(true).map_err(|e| std::io::Error::other(e.to_string()))
        };
        drop(lease);
        saved
    }

    /// Moves the files sealed while the vault was locked into the library. A sealed file that does not open with
    /// this vault's key, or whose destination leaves the library, is set aside as `.rejected` and the others go on.
    pub fn import_sealed(&self) -> crate::Result<Imported> {
        let mut report = Imported::default();
        for sealed in self.vault.sealed_files()? {
            match self.import_one(&sealed) {
                Ok(()) => {
                    fs::remove_file(&sealed)?;
                    report.imported += 1;
                }
                Err(crate::Error::Io(e)) => return Err(e.into()),
                Err(_) => {
                    fs::rename(&sealed, sealed.with_extension("rejected"))?;
                    report.rejected += 1;
                }
            }
        }
        Ok(report)
    }

    fn import_one(&self, sealed: &Path) -> crate::Result<()> {
        let opened = self.vault.open_sealed(File::open(sealed)?)?;
        let relative = Path::new(&opened.meta.path);
        if relative.as_os_str().is_empty()
            || relative.components().any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(crate::Error::Tampered("sealed file destination"));
        }
        let mut dest = self.mountpoint.join(relative);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // Never over an existing photo: the sealed one gets a new name.
        let stem = relative.file_stem().and_then(|s| s.to_str()).unwrap_or("import").to_string();
        let ext = relative.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
        let mut n = 1;
        while dest.exists() {
            dest = dest.with_file_name(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        let partial = dest.with_file_name(format!(".{stem}{ext}.importing"));
        let mut out = File::create(&partial)?;
        opened.copy_to(&mut out)?;
        out.sync_all()?;
        fs::rename(&partial, &dest)?;
        Ok(())
    }

    /// Unmounts and waits for the session to end. Something may hold the mount for a moment (a desktop service
    /// probing a new mount, a file still being released): the unmount is tried again for a few seconds before
    /// giving up with `EBUSY`.
    pub fn unmount(mut self) -> std::io::Result<()> {
        let Some(session) = self.session.take() else { return Ok(()) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let status = std::process::Command::new("fusermount3")
                .arg("-u")
                .arg(&self.mountpoint)
                .stderr(std::process::Stdio::null())
                .status();
            let ended = match status {
                // Unmounted: the session ends by itself.
                Ok(status) if status.success() => session.join(),
                // No fusermount3 to run: let fuser do it.
                Err(_) => session.umount_and_join(),
                Ok(_) if std::time::Instant::now() >= deadline => session.umount_and_join(),
                Ok(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
            };
            let finished = self.finish();
            return ended.and(finished);
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.umount_and_join();
        }
        let _ = self.finish();
    }
}

/// Mounts the vault's plaintext view at `mountpoint` (created, mode 0700), visible to its owner only.
pub fn mount(vault: Vault, mountpoint: &Path) -> crate::Result<Mounted> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(mountpoint)?;
    fs::set_permissions(mountpoint, fs::Permissions::from_mode(0o700))?;
    // One machine at a time, then the manifest (which refuses a rolled-back vault).
    let lease = Lease::acquire(vault.root())?;
    let lost = lease.lost();
    let manifest = Arc::new(Manifest::open(&vault)?);
    let vault = Arc::new(vault);
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("cleanroom".into()),
        MountOption::Subtype("cleanroom".into()),
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoAtime,
        MountOption::AutoUnmount,
    ];
    config.acl = SessionACL::Owner;
    config.n_threads = Some(4);
    let session = fuser::spawn_mount(VaultFs::new(vault.clone(), manifest.clone(), lost.clone()), mountpoint, &config)?;
    // The manifest is saved every few seconds while something changes, and once more, clean, on unmount.
    let stop = Arc::new(AtomicBool::new(false));
    let saver = {
        let (stop, manifest, lost) = (stop.clone(), manifest.clone(), lost.clone());
        std::thread::spawn(move || {
            let mut checked = false;
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                if !checked {
                    // Reported early, from one `stat` per file; opening these files would refuse them.
                    for key in manifest.missing_or_resized() {
                        eprintln!("cleanroom vault: {key} is missing or not the size the vault last wrote");
                    }
                    checked = true;
                }
                if manifest.dirty() && !lost.load(Ordering::SeqCst) && saved_long_ago() {
                    if let Err(e) = manifest.save(false) {
                        eprintln!("cleanroom vault: could not save the manifest: {e}");
                    }
                }
            }
        })
    };
    Ok(Mounted {
        session: Some(session),
        vault,
        mountpoint: mountpoint.to_path_buf(),
        manifest,
        lease: Some(lease),
        lost,
        saver: Some((stop, saver)),
    })
}

/// True at most once every 5 seconds, for the manifest saver.
fn saved_long_ago() -> bool {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
        return false;
    }
    *last = Some(std::time::Instant::now());
    true
}
