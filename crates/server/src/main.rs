//! `cleanroomd`: serves one Cleanroom library over HTTP.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
#[command(name = "cleanroomd", version, about = "Serve a Cleanroom library over HTTP (loopback only for now)")]
struct Args {
    /// Library folder (the one holding dedup/ and .cleanroom/).
    #[arg(long)]
    library: PathBuf,
    /// Catalogue database URL; defaults to the SQLite catalogue inside the library.
    #[arg(long)]
    database: Option<String>,
    /// Address to listen on.
    #[arg(long, default_value = cleanroom_server::DEFAULT_BIND)]
    bind: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    cleanroom_core::logging::setup(&format!("cleanroomd {}", env!("CARGO_PKG_VERSION")));
    let state = cleanroom_server::open(&args.library, args.database.as_deref()).await?;
    cleanroom_server::serve(state, args.bind).await
}
