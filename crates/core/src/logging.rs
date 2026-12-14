//! Cleanroom log: errors, crashes and memory use.
//!
//! Without it, a program launched from the applications menu leaves no trace when it stops.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_BYTES: u64 = 2_000_000;
const BACKUPS: usize = 3;

pub fn log_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| super::util::home_dir().map(|h| h.join("AppData").join("Local")))
            .unwrap_or_else(std::env::temp_dir)
            .join("Cleanroom")
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| super::util::home_dir().map(|h| h.join(".local").join("state")))
            .unwrap_or_else(std::env::temp_dir)
            .join("cleanroom")
    };
    let _ = fs::create_dir_all(&base);
    base
}

struct FileLogger {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl FileLogger {
    fn rotate(&self, file: &mut Option<File>) {
        let too_big = fs::metadata(&self.path).map(|m| m.len() >= MAX_BYTES).unwrap_or(false);
        if !too_big {
            return;
        }
        *file = None;
        for index in (1..BACKUPS).rev() {
            let from = self.path.with_extension(format!("log.{index}"));
            let to = self.path.with_extension(format!("log.{}", index + 1));
            let _ = fs::rename(from, to);
        }
        let _ = fs::rename(&self.path, self.path.with_extension("log.1"));
    }
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        // Dependencies (D-Bus, windowing...) only log their warnings.
        metadata.level() <= Level::Warn || (metadata.level() <= Level::Info && metadata.target().starts_with("cleanroom"))
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        self.rotate(&mut file);
        if file.is_none() {
            *file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        }
        if let Some(handle) = file.as_mut() {
            let thread = std::thread::current();
            let _ = writeln!(handle, "{} {} [{}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                             record.level(), thread.name().unwrap_or("?"), record.args());
        }
    }

    fn flush(&self) {
        if let Some(handle) = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = handle.flush();
        }
    }
}

/// Enables the file log and crash capture (crash.log). Returns the log path.
pub fn setup(name: &str) -> PathBuf {
    let folder = log_dir();
    let path = folder.join("cleanroom.log");
    let logger = FileLogger { path: path.clone(), file: Mutex::new(None) };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
    let crash = folder.join("crash.log");
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let message = format!("{} Crash in thread {}: {info}\n{}\n",
                              chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), thread.name().unwrap_or("?"),
                              std::backtrace::Backtrace::force_capture());
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&crash) {
            let _ = file.write_all(message.as_bytes());
        }
        log::error!("Unhandled error: {info}");
        previous(info);
    }));
    log::info!("Starting {name} (pid {}, Cleanroom {})", std::process::id(), env!("CARGO_PKG_VERSION"));
    path
}
