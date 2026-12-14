//! Shared helpers: paths, library lock, trash, sizes, parallel work.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};

// --------------------------------------------------------------------------- errors

/// Cancellation requested: copies already finished are kept.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Cancelled(pub String);

/// Read error on a source file: the file is skipped, the import goes on.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SourceError(pub String);

pub fn is_cancelled(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Cancelled>().is_some()
}

/// Disk errors that must stop the operation (disk full, read-only, quota).
pub fn is_fatal_io(error: &io::Error) -> bool {
    if matches!(error.kind(), io::ErrorKind::StorageFull | io::ErrorKind::ReadOnlyFilesystem
        | io::ErrorKind::QuotaExceeded) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        return code == libc::ENOSPC || code == libc::EROFS || code == libc::EDQUOT;
    }
    false
}

pub fn fatal_in(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<io::Error>().is_some_and(is_fatal_io))
}

// --------------------------------------------------------------------------- progress

/// (phase, current, total, message)
pub type Callback = Arc<dyn Fn(&str, usize, usize, &str) + Send + Sync>;

pub fn silent_callback() -> Callback {
    Arc::new(|_, _, _, _| {})
}

#[derive(Clone, Default)]
pub struct Flag(Arc<AtomicBool>);

impl Flag {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst)
    }
    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst)
    }
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    pub fn assign(&self, value: bool) {
        self.0.store(value, Ordering::SeqCst)
    }
}

// --------------------------------------------------------------------------- concurrent decodes

/// Decoding a 50 MP photo costs several hundred MB: the number of simultaneous decodes is limited for the
/// whole process (import, gallery, thumbnails, review), otherwise memory use soars.
pub struct Semaphore {
    count: Mutex<usize>,
    available: Condvar,
}

pub struct SemaphoreGuard<'a>(&'a Semaphore);

impl Semaphore {
    pub fn new(count: usize) -> Self {
        Self { count: Mutex::new(count.max(1)), available: Condvar::new() }
    }
    pub fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        while *count == 0 {
            count = self.available.wait(count).unwrap_or_else(|e| e.into_inner());
        }
        *count -= 1;
        SemaphoreGuard(self)
    }
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        self.0.available.notify_one();
    }
}

pub static DECODE_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| {
    let count = std::env::var("CLEANROOM_DECODES").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    Semaphore::new(count)
});

// --------------------------------------------------------------------------- paths

/// Equivalent of os.path.normcase(os.path.abspath()): comparison key for paths.
pub fn norm(path: &Path) -> String {
    let absolute = absolute(path);
    let text = absolute.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text
    }
}

/// Normalized absolute path without resolving links (like os.path.abspath).
pub fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|dir| dir.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut result = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    result
}

/// Resolved path (links followed) when possible, absolute otherwise.
pub fn resolve(path: &Path) -> PathBuf {
    let expanded = expand_user(path);
    fs::canonicalize(&expanded).map(strip_verbatim).unwrap_or_else(|_| absolute(&expanded))
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

pub fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
        if let Some(home) = home_dir() {
            return home.join(text[1..].trim_start_matches(['/', '\\']));
        }
    }
    path.to_path_buf()
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

pub fn inside(path: &Path, parent: &Path) -> bool {
    let child = norm(path);
    let parent = norm(parent);
    let sep = std::path::MAIN_SEPARATOR;
    child == parent || child.starts_with(&format!("{}{}", parent.trim_end_matches(sep), sep))
}

/// Relative path "a/b/c.jpg" (/ separator), like Path.relative_to().as_posix().
pub fn relative_posix(path: &Path, base: &Path) -> Option<String> {
    let relative = path.strip_prefix(base).ok()?;
    let parts: Vec<String> = relative.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    Some(parts.join("/"))
}

/// Joins a relative path "a/b" to a base.
pub fn join_posix(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for part in relative.split('/').filter(|p| !p.is_empty()) {
        path.push(part);
    }
    path
}

/// Parent folder of a relative posix path ("dedup/2024/07/a.jpg" -> "dedup/2024/07").
pub fn posix_parent(relative: &str) -> String {
    match relative.rfind('/') {
        Some(index) => relative[..index].to_string(),
        None => String::new(),
    }
}

pub fn posix_name(relative: &str) -> &str {
    relative.rsplit('/').next().unwrap_or(relative)
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn stem(path: &Path) -> String {
    path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Extension with the dot, as is (".JPG").
pub fn suffix(path: &Path) -> String {
    match path.file_name().map(|n| n.to_string_lossy().into_owned()) {
        Some(name) => {
            let trimmed = name.trim_start_matches('.');
            match trimmed.rfind('.') {
                Some(index) => trimmed[index..].to_string(),
                None => String::new(),
            }
        }
        None => String::new(),
    }
}

pub fn suffix_lower(path: &Path) -> String {
    suffix(path).to_lowercase()
}

pub fn with_name(path: &Path, name: &str) -> PathBuf {
    path.parent().map(|p| p.join(name)).unwrap_or_else(|| PathBuf::from(name))
}

pub fn with_added_suffix(path: &Path, extra: &str) -> PathBuf {
    with_name(path, &format!("{}{}", file_name(path), extra))
}

pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Case-insensitive comparison (str.casefold).
pub fn fold(text: &str) -> String {
    text.to_lowercase()
}

// --------------------------------------------------------------------------- files

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub size: u64,
    pub mtime_ns: i64,
}

pub fn mtime_ns(metadata: &fs::Metadata) -> i64 {
    match metadata.modified() {
        Ok(time) => system_time_ns(time),
        Err(_) => 0,
    }
}

pub fn system_time_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i64,
        Err(error) => -(error.duration().as_nanos() as i64),
    }
}

pub fn stat(path: &Path) -> io::Result<Stat> {
    let metadata = fs::metadata(path)?;
    Ok(Stat { size: metadata.len(), mtime_ns: mtime_ns(&metadata) })
}

pub fn is_file(path: &Path) -> bool {
    path.is_file()
}

/// Physical identity of a file (device, inode): detects hard links.
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        let handle = winapi_util::Handle::from_path_any(path).ok()?;
        let info = winapi_util::file::information(&handle).ok()?;
        Some((info.volume_serial_number(), info.file_index()))
    }
}

/// Copies a file's times and permissions (shutil.copystat), ignoring file systems that refuse.
pub fn copy_stat(source: &Path, destination: &Path) {
    if let Ok(metadata) = fs::metadata(source) {
        let mut times = fs::FileTimes::new();
        if let Ok(accessed) = metadata.accessed() {
            times = times.set_accessed(accessed);
        }
        if let Ok(modified) = metadata.modified() {
            times = times.set_modified(modified);
        }
        let _ = fs::set_times(destination, times);
        let _ = fs::set_permissions(destination, metadata.permissions());
    }
}

/// shutil.copy2: content, then times.
pub fn copy2(source: &Path, destination: &Path) -> io::Result<u64> {
    let copied = fs::copy(source, destination)?;
    copy_stat(source, destination);
    Ok(copied)
}

pub fn remove_file_quiet(path: &Path) {
    let _ = fs::remove_file(path);
}

/// os.replace: atomic replacement (Windows included).
pub fn replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

/// Neighboring "NAME*.json" files (Google JSON stored next to a media file).
pub fn sidecars_of(path: &Path) -> Vec<PathBuf> {
    let name = file_name(path);
    let Some(parent) = path.parent() else { return Vec::new() };
    let Ok(entries) = fs::read_dir(parent) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let other = entry.file_name().to_string_lossy().into_owned();
            (other.starts_with(&name) && other.ends_with(".json") && other.len() >= name.len() + 5)
                .then(|| entry.path())
        })
        .collect();
    found.sort();
    found
}

/// Moves the neighboring JSON files of a renamed media file: "a.jpg.json" follows "a.jpg" -> "b.jpg.json".
pub fn move_sidecars(old: &Path, new: &Path) -> io::Result<()> {
    let old_name = file_name(old);
    let new_name = file_name(new);
    for sidecar in sidecars_of(old) {
        let rest = &file_name(&sidecar)[old_name.len()..];
        replace(&sidecar, &with_name(new, &format!("{new_name}{rest}")))?;
    }
    Ok(())
}

/// Removes emptied folders, walking up to `stop` (excluded).
pub fn remove_empty_parents(folders: impl IntoIterator<Item = PathBuf>, stop: &Path) {
    let mut folders: Vec<PathBuf> = folders.into_iter().collect::<HashSet<_>>().into_iter().collect();
    folders.sort_by_key(|f| std::cmp::Reverse(f.components().count()));
    for mut folder in folders {
        while norm(&folder) != norm(stop) && inside(&folder, stop) {
            if fs::remove_dir(&folder).is_err() {
                break;
            }
            match folder.parent() {
                Some(parent) => folder = parent.to_path_buf(),
                None => break,
            }
        }
    }
}

pub fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
    }
    found
}

pub fn walk_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|k| k.is_dir()) {
                found.push(entry.path());
                stack.push(entry.path());
            }
        }
    }
    found
}

pub fn tree_size(root: &Path) -> u64 {
    walk_files(root).iter().filter_map(|p| fs::metadata(p).ok()).map(|m| m.len()).sum()
}

// --------------------------------------------------------------------------- disk

#[derive(Clone, Copy, Debug, Default)]
pub struct DiskUsage {
    pub total: u64,
    pub free: u64,
}

thread_local! {
    static DISK_USAGE_OVERRIDE: std::cell::Cell<Option<DiskUsage>> = const { std::cell::Cell::new(None) };
}

/// Overrides, for the current thread only, the disk space returned by `disk_usage` (tests: disk full).
/// `None` restores the real measurement.
pub fn override_disk_usage(usage: Option<DiskUsage>) {
    DISK_USAGE_OVERRIDE.with(|cell| cell.set(usage));
}

pub fn disk_usage(path: &Path) -> DiskUsage {
    if let Some(usage) = DISK_USAGE_OVERRIDE.with(|cell| cell.get()) {
        return usage;
    }
    DiskUsage {
        total: fs4::total_space(path).unwrap_or(0),
        free: fs4::available_space(path).unwrap_or(0),
    }
}

// --------------------------------------------------------------------------- text

pub fn size_text(size: u64) -> String {
    let mut value = size as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 1000.0 || unit == "TB" {
            return if unit == "B" || unit == "KB" {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.2} {unit}")
            };
        }
        value /= 1000.0;
    }
    format!("{size} B")
}

pub fn now() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

// --------------------------------------------------------------------------- trash

/// Sends a file to the trash (or deletes it permanently if asked).
pub fn discard(path: &Path, permanent: bool) -> Result<()> {
    if permanent {
        fs::remove_file(path)?;
        return Ok(());
    }
    trash::delete(path).map_err(|error| anyhow!("trash unavailable ({error})"))
}

// --------------------------------------------------------------------------- lock

pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    if pid == std::process::id() as i64 {
        return true;
    }
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if result == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess,
                                                    PROCESS_QUERY_LIMITED_INFORMATION};
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if handle.is_null() {
                return GetLastError() == 5; // access denied: process alive
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok == 0 || code == 259 // STILL_ACTIVE
        }
    }
}

/// Processing lock of a library: one import/sort at a time.
/// System lock (flock / LockFileEx) held during processing: released automatically if the program stops
/// abruptly, with no risk of a reused PID or a race between two processes. The file stays in place (deleting
/// it would let two processes lock two different files).
pub struct LibraryLock {
    _file: fs::File,
}

fn lock_path(library: &Path) -> PathBuf {
    library.join(".cleanroom").join("processing.lock")
}

impl LibraryLock {
    pub fn acquire(library: &Path) -> Result<Self> {
        use fs4::fs_std::FileExt;
        let path = lock_path(library);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
        if !file.try_lock_exclusive()? {
            return Err(anyhow!("Another Cleanroom import is already running."));
        }
        use std::io::{Seek, Write};
        let _ = file.set_len(0);
        let _ = file.rewind();
        let _ = writeln!(file, "{}", std::process::id());
        Ok(Self { _file: file })
    }
}

/// A task (import, sort...) holds this library's lock, in this process or another one.
pub fn library_busy(library: &Path) -> bool {
    use fs4::fs_std::FileExt;
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(lock_path(library)) else { return false };
    match file.try_lock_exclusive() {
        Ok(true) => {
            let _ = FileExt::unlock(&file);
            false
        }
        _ => true,
    }
}

// --------------------------------------------------------------------------- pattern matching

/// fnmatch.fnmatchcase: *, ?, [abc], [!abc].
pub fn fnmatch(name: &str, pattern: &str) -> bool {
    glob::Pattern::new(pattern)
        .map(|p| p.matches_with(name, glob::MatchOptions { case_sensitive: true, require_literal_separator: false,
                                                          require_literal_leading_dot: false }))
        .unwrap_or(name == pattern)
}

// --------------------------------------------------------------------------- disk care

/// Maximum bulk read and write throughput, all threads combined (MB/s). An import of several tens of GB at full
/// speed on the system disk can make some NVMe SSDs drop out: Cleanroom works in the background, it does not
/// need to go faster. `CLEANROOM_IO_MBPS=0` lifts the limit.
pub fn io_limit_bytes() -> u64 {
    static LIMIT: LazyLock<u64> = LazyLock::new(|| {
        std::env::var("CLEANROOM_IO_MBPS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(120)
            * 1_000_000
    });
    *LIMIT
}

/// Token bucket shared by the whole process.
struct Bucket {
    tokens: f64,
    last: std::time::Instant,
}

static BUCKET: LazyLock<Mutex<Bucket>> =
    LazyLock::new(|| Mutex::new(Bucket { tokens: 0.0, last: std::time::Instant::now() }));

/// Counts `bytes` read or written and waits if needed to stay under the maximum throughput.
pub fn throttle(bytes: usize) {
    let limit = io_limit_bytes() as f64;
    if limit <= 0.0 || bytes == 0 {
        return;
    }
    let wait = {
        let mut bucket = BUCKET.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        // At most half a second of credit: no burst after a pause.
        bucket.tokens = (bucket.tokens + now.duration_since(bucket.last).as_secs_f64() * limit).min(limit / 2.0);
        bucket.last = now;
        bucket.tokens -= bytes as f64;
        if bucket.tokens < 0.0 { -bucket.tokens / limit } else { 0.0 }
    };
    if wait > 0.0 {
        std::thread::sleep(std::time::Duration::from_secs_f64(wait));
    }
}

/// Reader whose throughput is limited by `throttle`.
pub struct Throttled<R>(pub R);

impl<R: io::Read> io::Read for Throttled<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(buffer)?;
        throttle(read);
        Ok(read)
    }
}

/// Writes to disk in small steps: data is pushed to the disk every 16 MB instead of piling up by the GB in the
/// cache and leaving in one block (a large burst saturates the SSD's SLC cache).
pub const SYNC_EVERY: u64 = 16 * 1024 * 1024;

/// Sequential read announced to the kernel (suitable read-ahead).
pub fn advise_sequential(file: &fs::File) {
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::fd::AsRawFd;
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL);
    }
    let _ = file;
}

/// Drops from the cache the pages of a file already read or written: reading 50 GB of photos must not evict
/// the rest of the system from the cache.
pub fn drop_cache(file: &fs::File) {
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::fd::AsRawFd;
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    let _ = file;
}

/// Flushes to disk, in one go, everything written to the file system of `path` (instead of one fsync per
/// file). Call it before deleting sources whose copy was just written.
pub fn sync_filesystem(path: &Path) {
    #[cfg(target_os = "linux")]
    if let Ok(folder) = fs::File::open(path) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::syncfs(folder.as_raw_fd());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
}

/// Copies `reader` into `file` at a limited rate, syncing regularly. Returns the number of bytes copied.
pub fn copy_gently(reader: &mut impl io::Read, file: &mut fs::File) -> io::Result<u64> {
    use io::Write;
    let mut buffer = vec![0u8; 1024 * 1024];
    let (mut total, mut unsynced) = (0u64, 0u64);
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        throttle(read);
        file.write_all(&buffer[..read])?;
        total += read as u64;
        unsynced += read as u64;
        if unsynced >= SYNC_EVERY {
            file.sync_data()?;
            drop_cache(file);
            unsynced = 0;
        }
    }
    Ok(total)
}

// --------------------------------------------------------------------------- memory

/// Returns freed memory to the system (glibc keeps it otherwise, especially with several threads).
pub fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Equivalent of MALLOC_ARENA_MAX=2, applied before the worker threads are created.
pub fn limit_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        unsafe {
            libc::mallopt(-8, 2);
        }
    }
}

pub fn memory_mb() -> u64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) / 1024;
            }
        }
    }
    0
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2)
}

pub fn which(program: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{program}.exe"), program.to_string()]
    } else {
        vec![program.to_string()]
    };
    for folder in std::env::split_paths(&paths) {
        for name in &names {
            let candidate = folder.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Command without a console window on Windows.
pub fn command(program: &Path) -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size_text(999), "999 B");
        assert_eq!(size_text(1_500), "2 KB");
        assert_eq!(size_text(2_500_000), "2.50 MB");
    }

    #[test]
    fn patterns() {
        assert!(fnmatch("whatsapp stickers", "*sticker*"));
        assert!(fnmatch("cache", "cache"));
        assert!(!fnmatch("caches", "cache"));
    }

    #[test]
    fn suffixes() {
        assert_eq!(suffix(Path::new("/a/b.JPG")), ".JPG");
        assert_eq!(suffix(Path::new("/a/.hidden")), "");
        assert_eq!(suffix(Path::new("/a/x.tar.gz")), ".gz");
    }
}
