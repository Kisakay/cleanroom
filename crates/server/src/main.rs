//! `cleanroomd`: serves one Cleanroom library over HTTP or HTTPS.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;
use cleanroom_server::tls::Certificate;

#[derive(Parser)]
#[command(name = "cleanroomd", version, about = "Serve a Cleanroom library (HTTPS required beyond this computer)")]
struct Args {
    /// Library folder (the one holding dedup/ and .cleanroom/).
    #[arg(long)]
    library: PathBuf,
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
    /// Folder of the built web dashboard (crates/web/dist), served at /.
    #[arg(long)]
    web: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    cleanroom_core::logging::setup(&format!("cleanroomd {}", env!("CARGO_PKG_VERSION")));
    let certificate = match (&args.tls_cert, &args.tls_key, args.tls_self_signed) {
        (Some(cert), Some(key), _) => Some(Certificate::Files { cert: cert.clone(), key: key.clone() }),
        (_, _, true) => Some(Certificate::SelfSigned {
            names: if args.tls_names.is_empty() { vec!["localhost".into()] } else { args.tls_names.clone() },
        }),
        _ => None,
    };
    let mut state = cleanroom_server::open(&args.library, args.database.as_deref()).await?;
    state.web_root = args.web.clone();
    let tls = certificate.map(|c| cleanroom_server::tls::load(&c, &args.library)).transpose()?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    println!("Cleanroom server on {scheme}://{}", args.bind);
    if let Some(tls) = &tls {
        println!("Certificate SHA-256: {}", tls.fingerprint);
    }
    if let Some(code) = state.setup_code() {
        println!("No account yet. Create the owner with this one-time setup code: {code}");
    }
    cleanroom_server::serve(state, args.bind, tls, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
