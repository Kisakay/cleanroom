//! Commands that talk to a Cleanroom server: remotes, owner setup, sign-in and sign-out, and server work.

use std::io::{BufRead, IsTerminal, Write};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use cleanroom_api::{JobKind, JobRequest, Scope, SessionToken};
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{config_dir, probe, Client, Remote, Remotes};
use serde_json::{json, Value};

#[derive(Subcommand)]
pub enum RemoteAction {
    /// add a server; a self-signed certificate is shown and must be confirmed
    Add {
        name: String,
        url: String,
        /// expected certificate fingerprint (SHA-256), instead of confirming interactively
        #[arg(long)]
        fingerprint: Option<String>,
        /// trust the certificate shown without asking
        #[arg(long)]
        yes: bool,
    },
    /// list the servers, the active one marked with *
    List,
    /// forget a server and this computer's key for it
    Remove { name: String },
    /// choose the server used by default
    Use { name: String },
}

#[derive(Subcommand)]
pub enum ServerAction {
    /// server health and library counters
    Status,
    /// recent background jobs
    Jobs,
    /// import a folder that is on the server (sources are kept)
    Import {
        /// folder path on the server
        source: String,
        #[arg(long)]
        sensitivity: Option<String>,
    },
    /// integrity check of the server library
    Verify,
    /// run a background job and follow it: install-model, index, install-face-models, faces,
    /// install-sensitive-model, sensitive, install-ocr-model, ocr, scan, verify
    Run { job: String },
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?)
}

fn keys() -> KeyStore {
    KeyStore::from_env(&config_dir())
}

fn ask(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn password(from_stdin: bool) -> Result<String> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    if !std::io::stdin().is_terminal() {
        bail!("No terminal to type the password: use --password-stdin");
    }
    Ok(rpassword::prompt_password("Password: ")?)
}

fn device_name(given: Option<String>) -> String {
    given
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_string()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "This computer".into())
}

fn parse_scopes(scopes: &[String]) -> Result<Vec<Scope>> {
    scopes.iter().map(|s| Scope::parse(s.trim()).ok_or_else(|| anyhow!("Unknown scope: {s}"))).collect()
}

pub fn remote(action: RemoteAction) -> Result<Value> {
    let folder = config_dir();
    let mut remotes = Remotes::load(&folder)?;
    match action {
        RemoteAction::Add { name, url, fingerprint, yes } => {
            if remotes.remotes.contains_key(&name) {
                bail!("A remote named {name} already exists");
            }
            let found = runtime()?.block_on(probe(&url))?;
            if let Some(actual) = &found.fingerprint {
                println!("{url} uses a self-signed certificate.\nSHA-256 fingerprint: {actual}");
                let trusted = match fingerprint {
                    Some(expected) => {
                        if !expected.trim().eq_ignore_ascii_case(actual) {
                            bail!("The certificate does not match the expected fingerprint: not added");
                        }
                        true
                    }
                    None if yes => true,
                    None if std::io::stdin().is_terminal() => {
                        println!("Compare it with the one the server printed at start.");
                        ask("Trust this certificate? [y/N] ")?.eq_ignore_ascii_case("y")
                    }
                    None => bail!("Confirm the certificate with --fingerprint or --yes"),
                };
                if !trusted {
                    bail!("Not added");
                }
            }
            remotes.remotes.insert(name.clone(), Remote { url, fingerprint: found.fingerprint, ..Remote::default() });
            if remotes.active.is_none() {
                remotes.active = Some(name.clone());
            }
            remotes.save(&folder)?;
            println!("Added {name} (Cleanroom {}, {} database). Next: cleanroom login --remote {name} --username …",
                     found.health.version, found.health.database);
        }
        RemoteAction::List => {
            for (name, remote) in &remotes.remotes {
                let marker = if remotes.active.as_deref() == Some(name) { "*" } else { " " };
                let signed = remote.username.as_deref().map_or("not signed in".to_string(), |u| format!("as {u}"));
                println!("{marker} {name}  {}  ({signed})", remote.url);
            }
            return Ok(json!(remotes.remotes.keys().collect::<Vec<_>>()));
        }
        RemoteAction::Remove { name } => {
            let remote = remotes.remotes.remove(&name).ok_or_else(|| anyhow!("Unknown remote: {name}"))?;
            keys().forget(&cleanroom_client::key_account(&name, &remote));
            if remotes.active.as_deref() == Some(&name) {
                remotes.active = None;
            }
            remotes.save(&folder)?;
            println!("Removed {name}.");
        }
        RemoteAction::Use { name } => {
            if !remotes.remotes.contains_key(&name) {
                bail!("Unknown remote: {name}");
            }
            remotes.active = Some(name.clone());
            remotes.save(&folder)?;
            println!("Now using {name}.");
        }
    }
    Ok(Value::Null)
}

/// Enrolls this computer with a password session and saves the remote.
fn enroll(remotes: &mut Remotes, name: &str, mut client: Client, session: &SessionToken, device: String,
          scopes: &[Scope]) -> Result<Value> {
    let remote = runtime()?.block_on(client.enroll(session, &device, scopes))?;
    remotes.remotes.insert(name.to_string(), remote);
    remotes.save(&config_dir())?;
    println!("Signed in to {name} as {}; this computer is enrolled as \"{device}\" ({}).", session.user.username,
             Scope::join(scopes));
    Ok(Value::Null)
}

pub fn setup(remote: Option<String>, username: String, code: String, device: Option<String>, from_stdin: bool)
             -> Result<Value> {
    let mut remotes = Remotes::load(&config_dir())?;
    let (name, chosen) = remotes.pick(remote.as_deref())?;
    let client = Client::new(&name, chosen, keys())?;
    let password = password(from_stdin)?;
    let session = runtime()?.block_on(client.setup(&code, &username, &password))?;
    enroll(&mut remotes, &name, client, &session, device_name(device), &[Scope::Read, Scope::Upload, Scope::Organise])
}

pub fn login(remote: Option<String>, username: String, device: Option<String>, scopes: Vec<String>, from_stdin: bool)
             -> Result<Value> {
    let mut remotes = Remotes::load(&config_dir())?;
    let (name, chosen) = remotes.pick(remote.as_deref())?;
    let scopes = parse_scopes(&scopes)?;
    let client = Client::new(&name, chosen, keys())?;
    let password = password(from_stdin)?;
    let runtime = runtime()?;
    let session = match runtime.block_on(client.password_login(&username, &password, None)) {
        Err(error) if error.to_string().contains("Two-factor code required") => {
            let code = ask("Two-factor code: ")?;
            runtime.block_on(client.password_login(&username, &password, Some(&code)))?
        }
        other => other?,
    };
    drop(runtime);
    enroll(&mut remotes, &name, client, &session, device_name(device), &scopes)
}

pub fn logout(remote: Option<String>) -> Result<Value> {
    let mut remotes = Remotes::load(&config_dir())?;
    let (name, chosen) = remotes.pick(remote.as_deref())?;
    Client::new(&name, chosen.clone(), keys())?.forget_key();
    remotes.remotes.insert(name.clone(), Remote { device_id: None, username: None, ..chosen });
    remotes.save(&config_dir())?;
    println!("Signed out of {name}. The device stays listed on the server until its owner revokes it.");
    Ok(Value::Null)
}

pub fn server(remote: Option<String>, action: ServerAction) -> Result<Value> {
    let remotes = Remotes::load(&config_dir())?;
    let (name, chosen) = remotes.pick(remote.as_deref())?;
    let client = Client::new(&name, chosen, keys())?;
    let runtime = runtime()?;
    runtime.block_on(async {
        let session = client.device_session().await.with_context(|| format!("signing in to {name}"))?;
        match action {
            ServerAction::Status => {
                let (health, stats) = (client.health().await?, client.stats(&session).await?);
                println!("{name}: Cleanroom {} ({} database)", health.version, health.database);
                println!("{} media: {} photos, {} videos, {:.1} GB; {} undated, {} favourites, {} albums, {} pairs to review",
                         stats.media, stats.images, stats.videos, stats.bytes as f64 / 1e9, stats.undated,
                         stats.favorites, stats.albums, stats.pending_review);
                Ok(serde_json::to_value(stats)?)
            }
            ServerAction::Jobs => {
                let jobs = client.jobs(&session).await?;
                for job in &jobs {
                    println!("#{}  {:?}  {:?}  {}  {}", job.id, job.kind, job.state, job.created,
                             job.source.as_deref().unwrap_or(""));
                }
                Ok(serde_json::to_value(jobs)?)
            }
            ServerAction::Import { source, sensitivity } => {
                let request = JobRequest { kind: JobKind::Import, source: Some(source), sensitivity, priority: 0 };
                follow(&client, &session, request).await
            }
            ServerAction::Verify => {
                let request = JobRequest { kind: JobKind::Verify, source: None, sensitivity: None, priority: 0 };
                follow(&client, &session, request).await
            }
            ServerAction::Run { job } => {
                let kind: JobKind = serde_json::from_value(Value::String(job.replace('-', "_")))
                    .map_err(|_| anyhow::anyhow!("Unknown job {job}: see `cleanroom server run --help`"))?;
                if matches!(kind, JobKind::Import | JobKind::Simulate) {
                    anyhow::bail!("Imports need a folder: use `cleanroom server import`");
                }
                let sensitivity = (kind == JobKind::Scan).then(|| "normal".to_string());
                let request = JobRequest { kind, source: None, sensitivity, priority: 0 };
                follow(&client, &session, request).await
            }
        }
    })
}

/// Submits a job and prints its progress until it ends.
async fn follow(client: &Client, session: &SessionToken, request: JobRequest) -> Result<Value> {
    let job = client.submit(session, &request).await?;
    println!("Job #{} queued.", job.id);
    let mut last = String::new();
    // A long job outlives a session: sign in again with the device key when the server refuses the old one.
    let mut session = session.clone();
    loop {
        let job = match client.job(&session, job.id).await {
            Err(error) if error.to_string().contains("401") => {
                session = client.device_session().await?;
                client.job(&session, job.id).await?
            }
            other => other?,
        };
        if let Some(progress) = &job.progress {
            let line = format!("[{}] {} ({}/{})", progress.phase, progress.message, progress.current, progress.total);
            if line != last {
                println!("{line}");
                last = line;
            }
        }
        if job.state.is_final() {
            println!("Job #{}: {:?}", job.id, job.state);
            if let Some(error) = &job.error {
                bail!("{error}");
            }
            return Ok(job.report.as_deref().and_then(|r| serde_json::from_str(r).ok()).unwrap_or(Value::Null));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
