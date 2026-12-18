//! Exclusive use of a vault (PROTOCOL.md, "Lease"): one machine at a time may mount it, even when the vault sits on
//! a network share that two machines see. File locks do not work reliably over NFS or SMB, so the holder writes a
//! lease file and renews it every 20 seconds; a lease not renewed for 2 minutes is stale (its holder stopped
//! without unlocking). After writing its lease a machine waits 2 seconds and reads it back, so that two machines
//! starting together do not both believe they won. A holder that finds someone else's lease when renewing (it was
//! paused longer than 2 minutes and another machine took over) stops writing: the mount turns read-only.

use crate::{random, Error, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const LEASE: &str = "lease.json";
/// How often the holder renews its lease (`CLEANROOM_VAULT_LEASE_RENEW_MS`, for tests).
fn renew() -> Duration {
    let ms = std::env::var("CLEANROOM_VAULT_LEASE_RENEW_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    Duration::from_millis(ms)
}
/// A lease not renewed for this long belongs to a holder that stopped.
pub const STALE: Duration = Duration::from_secs(120);

/// How long to wait before reading the lease back (`CLEANROOM_VAULT_LEASE_SETTLE_MS`, for tests).
fn settle() -> Duration {
    let ms = std::env::var("CLEANROOM_VAULT_LEASE_SETTLE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    Duration::from_millis(ms)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    holder: String,
    host: String,
    pid: u32,
    /// Seconds since 1970, by the holder's clock.
    renewed: u64,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn host() -> String {
    let mut buffer = [0u8; 256];
    let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0;
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    if ok { String::from_utf8_lossy(&buffer[..end]).into_owned() } else { "another machine".into() }
}

fn read(root: &Path) -> Option<Record> {
    serde_json::from_slice(&fs::read(root.join(LEASE)).ok()?).ok()
}

fn write(root: &Path, record: &Record) -> Result<()> {
    let temporary = root.join(format!("{LEASE}.{}", record.holder));
    fs::write(&temporary, serde_json::to_vec(record).expect("a lease serialises"))?;
    fs::rename(&temporary, root.join(LEASE))?;
    Ok(())
}

/// The lease of a mounted vault. Dropping it gives it back.
pub struct Lease {
    root: PathBuf,
    holder: String,
    lost: Arc<AtomicBool>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Lease {
    /// Takes the vault for this process, or says which machine has it.
    pub fn acquire(root: &Path) -> Result<Lease> {
        if let Some(current) = read(root) {
            if now().saturating_sub(current.renewed) < STALE.as_secs() {
                return Err(Error::Invalid(format!(
                    "this vault is open on {} (process {}): lock it there first, or wait {} seconds after that \
                     machine stopped",
                    current.host, current.pid, STALE.as_secs()
                )));
            }
        }
        let holder: String = random::<16>().iter().map(|b| format!("{b:02x}")).collect();
        let record = Record { holder: holder.clone(), host: host(), pid: std::process::id(), renewed: now() };
        write(root, &record)?;
        std::thread::sleep(settle());
        match read(root) {
            Some(found) if found.holder == holder => {}
            found => {
                let by = found.map(|f| f.host).unwrap_or_else(|| "another machine".into());
                return Err(Error::Invalid(format!("{by} opened this vault at the same moment: try again")));
            }
        }
        let lost = Arc::new(AtomicBool::new(false));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread = {
            let (root, lost, stop, mut record) = (root.to_path_buf(), lost.clone(), stop.clone(), record);
            std::thread::spawn(move || loop {
                let (flag, signal) = &*stop;
                let stopped = signal.wait_timeout_while(flag.lock().unwrap(), renew(), |stopped| !*stopped).unwrap();
                if *stopped.0 {
                    return;
                }
                drop(stopped);
                if read(&root).is_some_and(|found| found.holder != record.holder) {
                    eprintln!("cleanroom vault: another machine took this vault over; no more writes from here");
                    lost.store(true, Ordering::SeqCst);
                    return;
                }
                record.renewed = now();
                if let Err(e) = write(&root, &record) {
                    eprintln!("cleanroom vault: could not renew the lease: {e}");
                }
            })
        };
        Ok(Lease { root: root.to_path_buf(), holder, lost, stop, thread: Some(thread) })
    }

    /// Set when another machine took the vault over: nothing may be written any more.
    pub fn lost(&self) -> Arc<AtomicBool> {
        self.lost.clone()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let (flag, signal) = &*self.stop;
        *flag.lock().unwrap() = true;
        signal.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if read(&self.root).is_some_and(|found| found.holder == self.holder) {
            let _ = fs::remove_file(self.root.join(LEASE));
        }
    }
}
