//! `cleanroom vault`: create, mount and manage an encrypted library (crates/vault/PROTOCOL.md).

use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use cleanroom_vault::keys::Cost;
use cleanroom_vault::mount::mount;
use cleanroom_vault::{seal_into_inbox, Vault};
use serde_json::{json, Value};
use zeroize::Zeroizing;

#[derive(Subcommand)]
pub enum VaultAction {
    /// create an empty vault and show its 24-word master key, once
    Create {
        vault: PathBuf,
        /// also set a day-to-day passphrase
        #[arg(long)]
        passphrase: bool,
    },
    /// mount the plaintext library in RAM until Enter is pressed
    Mount {
        vault: PathBuf,
        /// where to mount it (default: under $XDG_RUNTIME_DIR)
        mountpoint: Option<PathBuf>,
        /// unlock with the passphrase rather than the 24 words
        #[arg(long)]
        passphrase: bool,
    },
    /// add a file to a locked vault, encrypted to its post-quantum public key; it enters the library at the next
    /// unlock
    Seal {
        vault: PathBuf,
        file: PathBuf,
        /// path inside the library (default: the file name)
        #[arg(long)]
        to: Option<String>,
    },
    /// set, change or (--remove) remove the passphrase; asks for the 24 words
    Passphrase {
        vault: PathBuf,
        #[arg(long)]
        remove: bool,
    },
    /// whether a folder is a vault, whether it has a passphrase, and its public key fingerprint
    Info { vault: PathBuf },
}

/// A secret from the terminal, hidden, or one line of standard input when it is not a terminal (scripts).
fn secret(prompt: &str) -> Result<Zeroizing<String>> {
    if std::io::stdin().is_terminal() {
        return Ok(Zeroizing::new(rpassword::prompt_password(prompt)?));
    }
    let mut line = Zeroizing::new(String::new());
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(Zeroizing::new(line.trim_end_matches(['\n', '\r']).to_string()))
}

fn new_passphrase() -> Result<Zeroizing<String>> {
    let first = secret("New passphrase: ")?;
    if first.chars().count() < 8 {
        bail!("A passphrase needs at least 8 characters");
    }
    if std::io::stdin().is_terminal() && *secret("Again: ")? != *first {
        bail!("The two passphrases differ");
    }
    Ok(first)
}

fn unlock(vault: &Path, passphrase: bool) -> Result<Vault> {
    Ok(if passphrase {
        Vault::unlock_with_passphrase(vault, &secret("Passphrase: ")?)?
    } else {
        Vault::unlock_with_words(vault, &secret("The 24 words: ")?)?
    })
}

pub fn vault(action: VaultAction) -> Result<Value> {
    match action {
        VaultAction::Create { vault, passphrase } => {
            let passphrase = passphrase.then(new_passphrase).transpose()?;
            let (created, words) = Vault::create(&vault, passphrase.as_deref().map(|p| (p.as_str(), Cost::STRONG)))?;
            drop(created);
            println!("Vault created in {}.", vault.display());
            println!();
            println!("Master key, shown only now. Write these 24 words down, in order, and keep them offline:");
            println!("whoever has them has the library, and without them (or the passphrase) it cannot be opened.");
            println!();
            for (i, chunk) in words.as_str().split(' ').collect::<Vec<_>>().chunks(4).enumerate() {
                let line: Vec<String> =
                    chunk.iter().enumerate().map(|(j, w)| format!("{:>2}. {w:<9}", i * 4 + j + 1)).collect();
                println!("  {}", line.join("  "));
            }
            println!();
            Ok(json!({"vault": vault, "fingerprint": cleanroom_vault::public_key_fingerprint(&vault)?}))
        }
        VaultAction::Mount { vault, mountpoint, passphrase } => {
            cleanroom_vault::harden_process();
            let unlocked = unlock(&vault, passphrase)?;
            let at = match mountpoint {
                Some(at) => at,
                None => default_mountpoint(&vault)?,
            };
            let mounted = mount(unlocked, &at).with_context(|| format!("mounting at {}", at.display()))?;
            let report = mounted.import_sealed()?;
            if report.imported + report.rejected > 0 {
                println!("{} sealed file(s) imported, {} set aside.", report.imported, report.rejected);
            }
            println!("Mounted at {} (RAM only). Press Enter to lock.", at.display());
            let _ = std::io::stdin().lock().read_line(&mut String::new());
            mounted.unmount().context("unmounting (is a file still open there?)")?;
            println!("Locked.");
            Ok(json!({"mountpoint": at}))
        }
        VaultAction::Seal { vault, file, to } => {
            let to = match to {
                Some(to) => to,
                None => file.file_name().and_then(|n| n.to_str()).context("the file has no usable name")?.to_string(),
            };
            let mut source = std::fs::File::open(&file).with_context(|| format!("opening {}", file.display()))?;
            let sealed = seal_into_inbox(&vault, &to, &mut source)?;
            Ok(json!({"sealed": sealed, "to": to}))
        }
        VaultAction::Passphrase { vault, remove } => {
            let mut unlocked = unlock(&vault, false)?;
            if remove {
                unlocked.set_passphrase(None)?;
                println!("Passphrase removed: only the 24 words open the vault now.");
            } else {
                let passphrase = new_passphrase()?;
                unlocked.set_passphrase(Some((&passphrase, Cost::STRONG)))?;
                println!("Passphrase set.");
            }
            Ok(Value::Null)
        }
        VaultAction::Info { vault } => {
            if !Vault::is_vault(&vault) {
                return Ok(json!({"vault": false}));
            }
            let waiting = std::fs::read_dir(vault.join(cleanroom_vault::INBOX))?
                .filter(|e| e.as_ref().is_ok_and(|e| e.path().extension().is_some_and(|x| x == "sealed")))
                .count();
            Ok(json!({
                "vault": true,
                "passphrase": Vault::has_passphrase(&vault)?,
                "fingerprint": cleanroom_vault::public_key_fingerprint(&vault)?,
                "sealed_waiting": waiting,
            }))
        }
    }
}

/// The same place the server mounts it: `$XDG_RUNTIME_DIR/cleanroom/vault-<fingerprint>`.
fn default_mountpoint(vault: &Path) -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).context("XDG_RUNTIME_DIR is not set")?;
    let fingerprint = cleanroom_vault::public_key_fingerprint(vault)?;
    Ok(runtime.join("cleanroom").join(format!("vault-{}", &fingerprint[..16])))
}
