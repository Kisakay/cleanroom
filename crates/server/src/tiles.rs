//! Map tiles, fetched by the server and kept on its disk.
//!
//! The dashboard and the phone ask the server, never the tile server: OpenStreetMap (or the server set in
//! `$CLEANROOM_MAP_TILES`, a `{z}/{x}/{y}` URL template) sees one fetch per tile from this server, and not which
//! areas each device looks at, nor its address. Tiles fetched once keep working offline. They are refreshed after
//! 30 days, and an old tile is still served when the tile server cannot be reached.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use cleanroom_api::Scope;

use crate::auth::Caller;
use crate::{AppState, Failure};

const DEFAULT_TILES: &str = "https://tile.openstreetmap.org/{z}/{x}/{y}.png";
const MAX_ZOOM: u32 = 19;
const FRESH: Duration = Duration::from_secs(30 * 24 * 3600);

fn template() -> String {
    std::env::var("CLEANROOM_MAP_TILES").ok().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| DEFAULT_TILES.into())
}

fn http() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(crate::tls::provider())
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        // OpenStreetMap's tile policy asks for an agent that says who is asking.
        reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .user_agent(concat!("Cleanroom/", env!("CARGO_PKG_VERSION"), " (self-hosted photo library; tile cache)"))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("HTTP client")
    })
}

/// `z`, `x` and `y` (with or without `.png`) when they name a tile of the world.
fn coordinates(z: u32, x: u32, y: &str) -> Option<(u32, u32, u32)> {
    let y: u32 = y.strip_suffix(".png").unwrap_or(y).parse().ok()?;
    (z <= MAX_ZOOM && x < 1 << z && y < 1 << z).then_some((z, x, y))
}

fn png(bytes: Vec<u8>) -> Response {
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=604800"));
    response
}

async fn fetch(z: u32, x: u32, y: u32) -> anyhow::Result<Vec<u8>> {
    let url = template().replace("{z}", &z.to_string()).replace("{x}", &x.to_string()).replace("{y}", &y.to_string());
    let response = http().get(&url).send().await?.error_for_status()?;
    let bytes = response.bytes().await?;
    anyhow::ensure!(bytes.starts_with(b"\x89PNG") || bytes.starts_with(b"\xff\xd8"), "not a picture");
    Ok(bytes.to_vec())
}

/// `GET /api/v1/tiles/{z}/{x}/{y}`: a map tile, from the cache or the tile server.
pub async fn tile(State(state): State<Arc<AppState>>, caller: Caller, Path((z, x, y)): Path<(u32, u32, String)>)
                  -> Result<Response, Failure> {
    caller.require(Scope::Read)?;
    let (z, x, y) = coordinates(z, x, &y).ok_or_else(|| Failure(StatusCode::BAD_REQUEST, "No such tile".into()))?;
    let path: PathBuf = state.library.join(".cleanroom").join("tiles").join(z.to_string()).join(x.to_string())
        .join(format!("{y}.png"));
    let cached = tokio::fs::read(&path).await.ok();
    let fresh = tokio::fs::metadata(&path).await.ok().and_then(|m| m.modified().ok())
        .and_then(|time| time.elapsed().ok()).is_some_and(|age| age < FRESH);
    if let (Some(bytes), true) = (&cached, fresh) {
        return Ok(png(bytes.clone()));
    }
    match fetch(z, x, y).await {
        Ok(bytes) => {
            if let Some(parent) = path.parent() {
                let temp = path.with_extension("part");
                let written = async {
                    tokio::fs::create_dir_all(parent).await?;
                    tokio::fs::write(&temp, &bytes).await?;
                    tokio::fs::rename(&temp, &path).await
                }.await;
                if let Err(error) = written {
                    log::warn!("Could not keep the map tile {z}/{x}/{y}: {error}");
                }
            }
            Ok(png(bytes))
        }
        Err(error) => match cached {
            Some(bytes) => Ok(png(bytes)),
            None => Err(Failure(StatusCode::BAD_GATEWAY, format!("The map tile could not be fetched: {error}"))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::coordinates;

    #[test]
    fn only_tiles_of_the_world_are_asked_for() {
        assert_eq!(coordinates(0, 0, "0.png"), Some((0, 0, 0)));
        assert_eq!(coordinates(3, 7, "5"), Some((3, 7, 5)));
        assert_eq!(coordinates(3, 8, "0.png"), None);
        assert_eq!(coordinates(20, 0, "0.png"), None);
        assert_eq!(coordinates(2, 0, "../../x"), None);
    }
}
