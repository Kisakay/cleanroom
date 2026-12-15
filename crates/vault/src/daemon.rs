//! The process that holds the keys and serves the mount.
//!
//! A program must not use a FUSE file system that it serves itself: a page fault on a file of the mount (SQLite
//! maps its WAL index with `mmap`) holds the process's memory lock while it waits for a reply that the same
//! process has to produce, and everything stops. So the server never mounts a vault itself: it starts a daemon
//! (its own executable, with a hidden flag), gives it the key over a pipe, and only uses the mount point. The
//! keys then live in the daemon alone.
//!
//! Protocol, one JSON line each way: the parent sends a [`Request`]; the daemon answers [`Reply::Mounted`] or
//! [`Reply::Failed`] (and exits). After `Mounted`, the line `lock` or the end of its input (the parent died)
//! unmounts; the daemon answers [`Reply::Locked`] and exits.

use crate::mount::{mount, Imported};
use crate::{Error, Result, Vault};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use zeroize::Zeroize;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    Words(String),
    Passphrase(String),
}

impl Drop for Request {
    fn drop(&mut self) {
        match self {
            Request::Words(s) | Request::Passphrase(s) => s.zeroize(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Mounted { imported: usize, rejected: usize },
    Failed { kind: Failure, message: String },
    Locked,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    WrongKey,
    Words,
    Invalid,
    Other,
}

fn send(out: &mut impl Write, reply: &Reply) -> std::io::Result<()> {
    writeln!(out, "{}", serde_json::to_string(reply).expect("a reply serialises"))?;
    out.flush()
}

/// The daemon side: unlocks, mounts, imports the sealed files, then serves until told to lock.
pub fn serve(root: &Path, mountpoint: &Path) -> Result<()> {
    crate::harden_process();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = zeroize::Zeroizing::new(String::new());
    stdin.lock().read_line(&mut line)?;
    let request: Request = serde_json::from_str(line.trim()).map_err(|_| Error::Invalid("bad request".into()))?;
    line.zeroize();
    let unlocked = match &request {
        Request::Words(words) => Vault::unlock_with_words(root, words),
        Request::Passphrase(passphrase) => Vault::unlock_with_passphrase(root, passphrase),
    };
    drop(request);
    let mounted = match unlocked.and_then(|vault| mount(vault, mountpoint)) {
        Ok(mounted) => mounted,
        Err(e) => {
            let kind = match e {
                Error::WrongKey => Failure::WrongKey,
                Error::Words(_) => Failure::Words,
                Error::Invalid(_) => Failure::Invalid,
                _ => Failure::Other,
            };
            // The parent rebuilds the error from its kind: send the inner message, not the full text.
            let message = match &e {
                Error::Words(inner) | Error::Invalid(inner) => inner.clone(),
                _ => e.to_string(),
            };
            send(&mut stdout, &Reply::Failed { kind, message })?;
            return Ok(());
        }
    };
    let report = match mounted.import_sealed() {
        Ok(report) => report,
        Err(e) => {
            eprintln!("cleanroom vault daemon: importing sealed files: {e}");
            Imported::default()
        }
    };
    send(&mut stdout, &Reply::Mounted { imported: report.imported, rejected: report.rejected })?;
    // Until `lock`, or the end of the input when the parent goes away.
    let mut command = String::new();
    loop {
        command.clear();
        if stdin.lock().read_line(&mut command)? == 0 || command.trim() == "lock" {
            break;
        }
    }
    let result = mounted.unmount();
    let _ = send(&mut stdout, &Reply::Locked);
    result.map_err(Error::Io)
}

/// The parent side: a running daemon and its mount.
pub struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    mountpoint: PathBuf,
}

impl Daemon {
    /// Starts `command` (which must end up in [`serve`]) and unlocks with `request`.
    pub fn start(mut command: Command, mountpoint: &Path, request: Request) -> Result<(Daemon, Imported)> {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        let mut line = serde_json::to_string(&request).expect("a request serialises");
        drop(request);
        let written = writeln!(stdin, "{line}").and_then(|_| stdin.flush());
        line.zeroize();
        written?;
        let mut daemon = Daemon { child, stdin: Some(stdin), stdout, mountpoint: mountpoint.to_path_buf() };
        match daemon.reply()? {
            Reply::Mounted { imported, rejected } => Ok((daemon, Imported { imported, rejected })),
            Reply::Failed { kind, message } => {
                let _ = daemon.child.wait();
                Err(match kind {
                    Failure::WrongKey => Error::WrongKey,
                    Failure::Words => Error::Words(message),
                    Failure::Invalid => Error::Invalid(message),
                    Failure::Other => Error::Io(std::io::Error::other(message)),
                })
            }
            Reply::Locked => Err(Error::Invalid("the vault daemon stopped".into())),
        }
    }

    fn reply(&mut self) -> Result<Reply> {
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            let status = self.child.wait()?;
            return Err(Error::Io(std::io::Error::other(format!("the vault daemon exited ({status})"))));
        }
        serde_json::from_str(line.trim()).map_err(|_| Error::Invalid(format!("unexpected daemon reply: {line}")))
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Unmounts and stops the daemon.
    pub fn lock(mut self) -> Result<()> {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "lock").and_then(|_| stdin.flush());
        }
        let reply = self.reply();
        let status = self.child.wait()?;
        match reply {
            Ok(Reply::Locked) if status.success() => Ok(()),
            _ => Err(Error::Io(std::io::Error::other(format!("the vault could not be unmounted cleanly ({status})")))),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Closing its input makes the daemon unmount and exit.
        self.stdin.take();
        let _ = self.child.wait();
    }
}
