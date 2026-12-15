//! `cleanroomd`: serves one Cleanroom library over HTTP or HTTPS.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clap::Parser;
use cleanroom_server::tls::Certificate;
use cleanroom_server::vault::Sealed;

#[derive(Parser)]
#[command(name = "cleanroomd", version, about = "Serve a Cleanroom library (HTTPS required beyond this computer)")]
struct Args {
    /// Library folder (the one holding dedup/ and .cleanroom/).
    #[arg(long, required_unless_present = "vault", conflicts_with = "vault")]
    library: Option<PathBuf>,
    /// Internal: serve the mount of --vault at --mountpoint, keys given on standard input.
    #[arg(long, hide = true, requires = "vault", requires = "mountpoint")]
    vault_daemon: bool,
    #[arg(long, hide = true)]
    mountpoint: Option<PathBuf>,
    /// Encrypted vault holding the library (see `cleanroom vault create`). The server starts sealed and serves
    /// the library once unlocked from the dashboard, mounted in RAM.
    #[arg(long)]
    vault: Option<PathBuf>,
    /// Catalogue database URL; defaults to the SQLite catalogue inside the library.
    #[arg(long)]
    database: Option<String>,
    /// Address to listen on. Anything but a loopback address needs TLS.
    #[arg(long, default_value = cleanroom_server::DEFAULT_BIND)]
    bind: SocketAddr,
    /// TLS certificate chain (PEM), with --tls-key.
    #[arg(long, requires = "tls_key", conflicts_with = "tls_self_signed")]
    tls_cert: Option<PathBuf>,
    /// TLS private key (PEM), with --tls-cert.
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Use a self-signed certificate, created once in .cleanroom/tls/ (clients pin its fingerprint).
    #[arg(long)]
    tls_self_signed: bool,
    /// Host name or address the self-signed certificate is valid for (repeat for several; default: localhost).
    #[arg(long = "tls-name")]
    tls_names: Vec<String>,
    /// Also serve HTTPS on this address (a VPN's, say), while --bind stays plain HTTP on this computer. Needs
    /// --tls-self-signed or --tls-cert/--tls-key; the address may come up after the server starts.
    #[arg(long)]
    tls_bind: Option<SocketAddr>,
    /// Folder of the built web dashboard (crates/web/dist), served at /.
    #[arg(long)]
    web: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if args.vault_daemon {
        // Standard output carries the daemon protocol: nothing else may be printed there.
        let (root, at) = (args.vault.expect("required"), args.mountpoint.expect("required"));
        return cleanroom_vault::daemon::serve(&root, &at).map_err(Into::into);
    }
    cleanroom_core::logging::setup(&format!("cleanroomd {}", env!("CARGO_PKG_VERSION")));
    if args.vault.is_some() {
        // Before any thread starts: no core dumps, and temporary files in RAM rather than in /tmp.
        cleanroom_vault::harden_process();
        let temp = cleanroom_server::vault::temp_dir()?;
        unsafe { std::env::set_var("TMPDIR", temp) };
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run(args))
}

fn certificate(args: &Args) -> Option<Certificate> {
    match (&args.tls_cert, &args.tls_key, args.tls_self_signed) {
        (Some(cert), Some(key), _) => Some(Certificate::Files { cert: cert.clone(), key: key.clone() }),
        (_, _, true) => Some(Certificate::SelfSigned {
            names: if args.tls_names.is_empty() { vec!["localhost".into()] } else { args.tls_names.clone() },
        }),
        _ => None,
    }
}

/// TLS for --bind, and the extra HTTPS listener: with --tls-bind the certificate goes to the latter only.
fn listeners(certificate: Option<cleanroom_server::tls::Tls>, args: &Args)
             -> anyhow::Result<(Option<cleanroom_server::tls::Tls>, Option<(SocketAddr, cleanroom_server::tls::Tls)>)> {
    match (args.tls_bind, certificate) {
        (Some(address), Some(tls)) => Ok((None, Some((address, tls)))),
        (Some(_), None) => anyhow::bail!("--tls-bind needs a certificate: --tls-self-signed, or --tls-cert and --tls-key"),
        (None, tls) => Ok((tls, None)),
    }
}

async fn run(args: Args) -> anyhow::Result<()> {
    let stop = Arc::new(tokio::sync::Notify::new());
    let stopping = Arc::new(AtomicBool::new(false));
    {
        let (stop, stopping) = (stop.clone(), stopping.clone());
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            stopping.store(true, Ordering::SeqCst);
            stop.notify_waiters();
        });
    }
    let Some(root) = args.vault.clone() else {
        let library = args.library.clone().expect("clap requires --library without --vault");
        let certificate = certificate(&args).map(|c| cleanroom_server::tls::load(&c, &library)).transpose()?;
        let mut state = cleanroom_server::open(&library, args.database.as_deref()).await?;
        state.web_root = args.web.clone();
        announce(&certificate, &state);
        let (tls, extra) = listeners(certificate, &args)?;
        return cleanroom_server::serve_also(state, args.bind, tls, extra, async move { stop.notified().await }).await;
    };

    // The TLS certificate of a vault lives next to it, so it can be served while sealed.
    let certificate = certificate(&args).map(|c| cleanroom_server::tls::load(&c, &root)).transpose()?;
    if let Some(tls) = &certificate {
        println!("Certificate SHA-256: {}", tls.fingerprint);
    }
    let (tls, extra) = listeners(certificate, &args)?;
    loop {
        // Sealed: only the unlock page, until the vault is mounted or the server stops.
        let sealed = Sealed::new(&root)?;
        println!("Cleanroom vault {} is locked: unlock it from the dashboard on {}://{}", root.display(),
                 if tls.is_some() { "https" } else { "http" }, args.bind);
        let app = cleanroom_server::vault::sealed_router(sealed.clone(), args.web.clone());
        let (waiting, ending) = (sealed.clone(), stop.clone());
        cleanroom_server::serve_router_also(app, "a locked vault", args.bind, tls.clone(), extra.clone(), async move {
            tokio::select! {
                _ = waiting.unlocked.notified() => {}
                _ = ending.notified() => {}
            }
        })
        .await?;
        let Some(mounted) = sealed.take() else { return Ok(()) };
        if stopping.load(Ordering::SeqCst) {
            return Ok(());
        }

        // Unlocked: the library, mounted in RAM.
        let library = mounted.mountpoint().to_path_buf();
        let mut state = cleanroom_server::open(&library, args.database.as_deref()).await?;
        state.web_root = args.web.clone();
        let lock = Arc::new(tokio::sync::Notify::new());
        state.vault_lock = Some(lock.clone());
        let store = state.store.clone();
        announce(&None, &state);
        let ending = stop.clone();
        cleanroom_server::serve_also(state, args.bind, tls.clone(), extra.clone(), async move {
            tokio::select! {
                _ = lock.notified() => {}
                _ = ending.notified() => {}
            }
        })
        .await?;
        store.close().await;
        // Let running jobs notice and let go of their files before unmounting.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if let Err(e) = tokio::task::spawn_blocking(move || mounted.lock()).await? {
            // Something still holds a file: exiting ends the FUSE session, and auto_unmount removes the mount.
            log::error!("The vault could not be unmounted ({e}); exiting so that it is");
            std::process::exit(1);
        }
        log::info!("Vault locked");
        if stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
    }
}

fn announce(tls: &Option<cleanroom_server::tls::Tls>, state: &cleanroom_server::AppState) {
    if let Some(tls) = tls {
        println!("Certificate SHA-256: {}", tls.fingerprint);
    }
    if let Some(code) = state.setup_code() {
        println!("No account yet. Create the owner with this one-time setup code: {code}");
    }
}
