//! Cleanroom command line.
//!
//! ```text
//!     cleanroom LIBRARY SOURCE                   (import, legacy shortcut)
//!     cleanroom import LIBRARY SOURCE [--delete-sources]
//!     cleanroom clean-source LIBRARY SOURCE
//!     cleanroom clear-duplicates LIBRARY
//!     cleanroom find-duplicates LIBRARY
//!     cleanroom verify LIBRARY
//!     cleanroom reorganize LIBRARY --layout day
//!     cleanroom backup LIBRARY TARGET [--with-duplicates]
//!     cleanroom simulate LIBRARY SOURCE
//!     cleanroom dedupe LIBRARY [--apply]
//!     cleanroom undo-dedupe LIBRARY
//!     cleanroom storage LIBRARY
//!     cleanroom compact LIBRARY
//!     cleanroom clean-cache LIBRARY
//!     cleanroom date LIBRARY [--apply]
//!     cleanroom merge LIBRARY OTHER_LIBRARY
//!     cleanroom stats LIBRARY
//!     cleanroom watch LIBRARY SOURCE [--interval 60]
//! ```

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::Value;

use cleanroom_core::catalog::{merge_library, Catalog};
use cleanroom_core::logging;
use cleanroom_core::media::source_snapshot;
use cleanroom_core::sorter::{PhotoSorter, SorterOptions, LAYOUTS, SENSITIVITY_LABELS};
use cleanroom_core::util::{self, Callback, Flag};

pub const COMMANDS: &[&str] = &[
    "import", "clean-source", "clear-duplicates", "find-duplicates", "verify", "reorganize", "backup", "simulate",
    "dedupe", "undo-dedupe", "storage", "compact", "clean-cache", "date", "merge", "stats", "watch", "remote", "setup",
    "login", "logout", "server", "vault", "help",
];

mod remote;
mod vault;

#[derive(Parser)]
#[command(name = "cleanroom", version, about = "Import and manage a Cleanroom photo library")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// import and file a folder
    Import {
        library: PathBuf,
        source: PathBuf,
        /// duplicate detection: exact, normal (default) or large
        #[arg(long, default_value = "normal", value_parser = sensitivities())]
        sensitivity: String,
        /// shortcut for --sensitivity exact
        #[arg(long)]
        exact: bool,
        /// move imported and verified sources to the trash
        #[arg(long = "delete-sources")]
        delete_sources: bool,
        /// move fully imported archives (ZIP, TGZ, TAR) to the trash
        #[arg(long = "delete-archives")]
        delete_archives: bool,
        /// ZIP archive password (repeatable)
        #[arg(long)]
        password: Vec<String>,
        /// prompt for the password of protected ZIPs
        #[arg(long = "ask-password")]
        ask_password: bool,
    },
    /// remove already imported files from the source
    #[command(name = "clean-source")]
    CleanSource {
        library: PathBuf,
        source: PathBuf,
        /// delete without using the trash
        #[arg(long)]
        permanent: bool,
    },
    /// remove duplicate copies (originals are kept)
    #[command(name = "clear-duplicates")]
    ClearDuplicates {
        library: PathBuf,
        /// delete without using the trash
        #[arg(long)]
        permanent: bool,
    },
    /// look for near-duplicates already present in dedup
    #[command(name = "find-duplicates")]
    FindDuplicates { library: PathBuf },
    /// check the integrity of the library
    Verify { library: PathBuf },
    /// file the library again
    Reorganize {
        library: PathBuf,
        #[arg(long, value_parser = layouts())]
        layout: String,
    },
    /// incremental backup
    Backup {
        library: PathBuf,
        target: PathBuf,
        #[arg(long = "with-duplicates")]
        with_duplicates: bool,
    },
    /// dry-run import: what would be copied, without touching anything
    Simulate { library: PathBuf, source: PathBuf },
    /// deduplicate the existing library (analysis, then --apply)
    Dedupe {
        library: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// put back the files moved by the last deduplication
    #[command(name = "undo-dedupe")]
    UndoDedupe { library: PathBuf },
    /// disk usage of the library
    Storage { library: PathBuf },
    /// identical duplicates as hard links (reclaims space)
    Compact { library: PathBuf },
    /// orphaned thumbnails, extractions, temporary files, catalogue
    #[command(name = "clean-cache")]
    CleanCache { library: PathBuf },
    /// suggest (then --apply) a date for undated photos
    Date {
        library: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// import another Cleanroom library with favourites and albums
    Merge { library: PathBuf, other: PathBuf },
    /// library statistics
    Stats { library: PathBuf },
    /// import new files automatically (without the interface)
    Watch {
        library: PathBuf,
        source: PathBuf,
        /// seconds between two checks
        #[arg(long, default_value_t = 60)]
        interval: u64,
    },
    /// servers this computer connects to (add, list, remove, use)
    Remote {
        #[command(subcommand)]
        action: remote::RemoteAction,
    },
    /// create the owner account of a new server, with the setup code it printed
    Setup {
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        username: String,
        #[arg(long)]
        code: String,
        #[arg(long)]
        device_name: Option<String>,
        /// read the password from standard input instead of prompting
        #[arg(long)]
        password_stdin: bool,
    },
    /// sign this computer in to a server (a password once, then a device key)
    Login {
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        username: String,
        #[arg(long)]
        device_name: Option<String>,
        /// permissions of this computer: read, upload, organise, delete, admin
        #[arg(long, value_delimiter = ',', default_value = "read,upload,organise")]
        scopes: Vec<String>,
        #[arg(long)]
        password_stdin: bool,
    },
    /// sign this computer out of a server (forgets its device key)
    Logout {
        #[arg(long)]
        remote: Option<String>,
    },
    /// work with a server: status, jobs, import, verify
    Server {
        #[arg(long, global = true)]
        remote: Option<String>,
        #[command(subcommand)]
        action: remote::ServerAction,
    },
    /// encrypted library: create, mount in RAM, seal files while locked, passphrase
    Vault {
        #[command(subcommand)]
        action: vault::VaultAction,
    },
}

fn sensitivities() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(SENSITIVITY_LABELS.iter().map(|(key, _)| *key))
}

fn layouts() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(LAYOUTS.iter().map(|(key, _)| *key))
}

fn progress() -> Callback {
    Arc::new(|phase, current, total, message| {
        if total > 0 && current != 1 && current != total && current % 25 != 0 {
            return;
        }
        let suffix = if total > 0 { format!(" ({current}/{total})") } else { String::new() };
        println!("[{phase}] {message}{suffix}");
    })
}

fn ask_password(archive: &Path, retry: bool) -> Option<String> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let prompt = if retry {
        "Wrong password, try again".to_string()
    } else {
        format!("Password for {}", util::file_name(archive))
    };
    rpassword::prompt_password(format!("{prompt} (empty to skip): ")).ok().filter(|p| !p.is_empty())
}

fn count(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) if n.as_f64().unwrap_or(0.0) != 0.0 => Some(n.to_string()),
        Value::Array(items) if !items.is_empty() => Some(items.len().to_string()),
        Value::Object(items) if !items.is_empty() => Some(items.len().to_string()),
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Bool(true) => Some("yes".into()),
        _ => None,
    }
}

pub fn report(result: &Value) {
    const LABELS: &[(&str, &str)] = &[
        ("unique", "New items"), ("duplicates", "Duplicates"), ("promoted", "Better versions"),
        ("deleted", "Deleted"), ("kept", "Kept"), ("found", "Near-duplicates to review"),
        ("checked", "Files checked"), ("indexed", "Files added to the catalogue"),
        ("moved", "Files moved"), ("copied", "Files copied"), ("skipped", "Already up to date"),
        ("archives_done", "Archives imported"), ("archives_deleted", "Archives deleted"),
        ("identical", "Identical copies"), ("similar", "Near-duplicates"), ("restored", "Files put back"),
        ("linked", "Duplicates compacted"), ("saved_bytes", "Bytes saved"), ("freed_bytes", "Bytes freed"),
        ("dated", "Photos dated"), ("suggested", "Dates suggested"), ("needed_bytes", "Bytes to copy"),
        ("favourites", "Favourites carried over"), ("album_items", "Album photos carried over"), ("ignored", "Ignored"),
    ];
    for (key, label) in LABELS {
        if let Some(text) = result.get(*key).and_then(count) {
            println!("{label}: {text}");
        }
    }
    if let Some(reasons) = result.get("reasons").and_then(Value::as_object) {
        for (reason, count) in reasons {
            println!("  • {reason}: {count}");
        }
    }
    for (key, label) in [("missing", "Missing"), ("corrupted", "Damaged"),
                         ("duplicates_in_dedup", "Duplicate copy in dedup")] {
        for path in result.get(key).and_then(Value::as_array).into_iter().flatten() {
            println!("✗ {label}: {}", path.as_str().unwrap_or_default());
        }
    }
    for error in result.get("errors").and_then(Value::as_array).into_iter().flatten() {
        println!("⚠ {}", error.as_str().unwrap_or_default());
    }
}

/// Headless watching: imports as soon as the source has been stable for two passes in a row.
fn watch(library: &Path, source: &Path, interval: u64, cancel: Flag) -> Result<Value> {
    println!("Watching {} every {interval} s (Ctrl+C to stop).", source.display());
    let (mut previous, mut processed) = (None, None);
    while !cancel.is_set() {
        let current = source_snapshot(source, Some(library));
        if current.is_some() && current == previous && current != processed {
            let options = SorterOptions { callback: progress(), cancel: cancel.clone(), ..SorterOptions::default() };
            let mut sorter = PhotoSorter::with_options(library, options)?;
            report(&sorter.import(source, false, false)?);
            processed = source_snapshot(source, Some(library));
        }
        previous = current;
        std::thread::sleep(std::time::Duration::from_secs(interval.max(5)));
    }
    Ok(Value::Null)
}

fn command_name(command: &Command) -> &'static str {
    match command {
        Command::Import { .. } => "import",
        Command::CleanSource { .. } => "clean-source",
        Command::ClearDuplicates { .. } => "clear-duplicates",
        Command::FindDuplicates { .. } => "find-duplicates",
        Command::Verify { .. } => "verify",
        Command::Reorganize { .. } => "reorganize",
        Command::Backup { .. } => "backup",
        Command::Simulate { .. } => "simulate",
        Command::Dedupe { .. } => "dedupe",
        Command::UndoDedupe { .. } => "undo-dedupe",
        Command::Storage { .. } => "storage",
        Command::Compact { .. } => "compact",
        Command::CleanCache { .. } => "clean-cache",
        Command::Date { .. } => "date",
        Command::Merge { .. } => "merge",
        Command::Stats { .. } => "stats",
        Command::Watch { .. } => "watch",
        Command::Remote { .. } => "remote",
        Command::Setup { .. } => "setup",
        Command::Login { .. } => "login",
        Command::Logout { .. } => "logout",
        Command::Server { .. } => "server",
        Command::Vault { .. } => "vault",
    }
}

fn sorter(library: &Path, cancel: &Flag) -> Result<PhotoSorter> {
    PhotoSorter::with_options(library, SorterOptions { callback: progress(), cancel: cancel.clone(),
                                                       ..SorterOptions::default() })
}

fn execute(command: Command, cancel: Flag) -> Result<Value> {
    Ok(match command {
        Command::Import { library, source, sensitivity, exact, delete_sources, delete_archives, password,
                          ask_password: prompt } => {
            let options = SorterOptions {
                callback: progress(),
                cancel,
                sensitivity: if exact { "exact".into() } else { sensitivity },
                zip_passwords: Arc::new(std::sync::Mutex::new(password)),
                password_provider: prompt.then(|| Arc::new(ask_password) as _),
                ..SorterOptions::default()
            };
            PhotoSorter::with_options(&library, options)?.import(&source, delete_sources, delete_archives)?
        }
        Command::CleanSource { library, source, permanent } => {
            sorter(&library, &cancel)?.clean_sources(&source, permanent)?
        }
        Command::ClearDuplicates { library, permanent } => sorter(&library, &cancel)?.clear_duplicates(permanent)?,
        Command::FindDuplicates { library } => sorter(&library, &cancel)?.scan_library()?,
        Command::Verify { library } => sorter(&library, &cancel)?.verify(true)?,
        Command::Reorganize { library, layout } => {
            let mut sorter = sorter(&library, &cancel)?;
            sorter.set_layout(&layout)?;
            sorter.reorganize()?
        }
        Command::Backup { library, target, with_duplicates } => {
            sorter(&library, &cancel)?.backup(&target, with_duplicates)?
        }
        Command::Simulate { library, source } => sorter(&library, &cancel)?.simulate(&source)?,
        Command::Dedupe { library, apply } => {
            let result = sorter(&library, &cancel)?.dedup_library(apply)?;
            for pair in result["pairs"].as_array().into_iter().flatten().take(50) {
                println!("  {}: keep {}  ←  set aside {}", pair["reason"].as_str().unwrap_or_default(),
                         pair["keep"].as_str().unwrap_or_default(), pair["other"].as_str().unwrap_or_default());
            }
            result
        }
        Command::UndoDedupe { library } => sorter(&library, &cancel)?.undo_dedup(None)?,
        Command::Storage { library } => {
            let result = sorter(&library, &cancel)?.storage_stats(20)?;
            for (name, info) in result["folders"].as_object().into_iter().flatten() {
                println!("  {name}: {} files, {:.2} GB", info["count"],
                         info["real_bytes"].as_f64().unwrap_or(0.0) / 1e9);
            }
            result
        }
        Command::Compact { library } => sorter(&library, &cancel)?.compact_duplicates()?,
        Command::CleanCache { library } => sorter(&library, &cancel)?.clean_cache()?,
        Command::Date { library, apply } => {
            let mut sorter = sorter(&library, &cancel)?;
            let suggestions = sorter.suggest_dates()?;
            for item in &suggestions {
                println!("  {} → {} ({})", item.path, item.date, item.origin);
            }
            if apply {
                sorter.apply_dates(&suggestions)
            } else {
                serde_json::json!({"suggested": suggestions.len()})
            }
        }
        Command::Merge { library, other } => merge_library(&library, &other, progress(), cancel, "normal")?,
        Command::Stats { library } => {
            let mut catalog = Catalog::open(&library)?;
            catalog.refresh(None, None, None)?;
            let stats = catalog.statistics()?;
            println!("{} media ({} photos, {} videos)", stats.total, stats.photos, stats.videos);
            for (year, count) in &stats.by_year {
                println!("  {year}: {count}");
            }
            for (camera, count) in &stats.by_camera {
                println!("  {camera}: {count}");
            }
            return Ok(serde_json::to_value(stats)?);
        }
        Command::Watch { library, source, interval } => {
            return watch(&library, &source, interval, cancel);
        }
        Command::Remote { action } => return remote::remote(action),
        Command::Setup { remote, username, code, device_name, password_stdin } => {
            return remote::setup(remote, username, code, device_name, password_stdin);
        }
        Command::Login { remote, username, device_name, scopes, password_stdin } => {
            return remote::login(remote, username, device_name, scopes, password_stdin);
        }
        Command::Logout { remote } => return remote::logout(remote),
        Command::Server { remote, action } => return remote::server(remote, action),
        Command::Vault { action } => return vault::vault(action),
    })
}

/// Legacy shortcut: cleanroom LIBRARY SOURCE
fn compat_argv(mut argv: Vec<String>) -> Vec<String> {
    if argv.len() > 1 && !COMMANDS.contains(&argv[1].as_str()) && !argv[1].starts_with('-') {
        argv.insert(1, "import".into());
    }
    argv
}

fn print_result(result: &Value) {
    if !result.is_null() && result.get("total").is_none() {
        println!();
        report(result);
    }
}

/// Runs a command and returns its result as JSON, without a log file or
/// exiting the process: used by tests and scripts.
pub fn run(argv: Vec<String>) -> Result<Value> {
    let cli = Cli::try_parse_from(compat_argv(argv))?;
    let result = execute(cli.command, Flag::new())?;
    print_result(&result);
    Ok(result)
}

/// Command-line entry point; returns the exit code.
pub fn main(argv: Vec<String>) -> i32 {
    let cli = match Cli::try_parse_from(compat_argv(argv)) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    };
    logging::setup(&format!("cleanroom-cli {}", command_name(&cli.command)));
    let cancel = Flag::new();
    match execute(cli.command, cancel) {
        Ok(result) => {
            print_result(&result);
            0
        }
        Err(error) if util::is_cancelled(&error) => {
            eprintln!("{error}");
            1
        }
        Err(error) => {
            eprintln!("Error: {error:#}");
            1
        }
    }
}
