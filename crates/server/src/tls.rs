//! HTTPS: TLS 1.3 only, with the hybrid post-quantum key exchange X25519MLKEM768 (ML-KEM, FIPS 203) preferred and
//! X25519 as the fallback for older clients.
//!
//! The certificate is either provided (`--tls-cert`, `--tls-key`, for example from Let's Encrypt) or self-signed:
//! generated once and kept in `.cleanroom/tls/`, so its fingerprint stays the same across restarts and clients can
//! pin it at their first connection.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

/// Where the certificate comes from.
#[derive(Clone, Debug)]
pub enum Certificate {
    /// PEM files provided by the administrator.
    Files { cert: PathBuf, key: PathBuf },
    /// Self-signed, generated on first use for these host names or addresses.
    SelfSigned { names: Vec<String> },
}

/// A ready TLS configuration and the SHA-256 fingerprint of its certificate.
#[derive(Clone)]
pub struct Tls {
    pub config: Arc<rustls::ServerConfig>,
    pub fingerprint: String,
}

/// SHA-256 of a certificate, as colon-separated hex (the form browsers and `openssl` show).
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// The rustls provider used by the server and its clients: aws-lc-rs, which offers X25519MLKEM768 first.
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn load(certificate: &Certificate, library: &Path) -> Result<Tls> {
    let (cert_path, key_path) = match certificate {
        Certificate::Files { cert, key } => (cert.clone(), key.clone()),
        Certificate::SelfSigned { names } => self_signed(&library.join(".cleanroom").join("tls"), names)?,
    };
    let certs = CertificateDer::pem_file_iter(&cert_path)
        .with_context(|| format!("reading {}", cert_path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("parsing {}", cert_path.display()))?;
    let first = certs.first().ok_or_else(|| anyhow!("{} holds no certificate", cert_path.display()))?;
    let fingerprint = fingerprint(first);
    let key = PrivateKeyDer::from_pem_file(&key_path).with_context(|| format!("reading {}", key_path.display()))?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("certificate and key do not match")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Tls { config: Arc::new(config), fingerprint })
}

/// Returns the self-signed certificate and key files, creating them on first use.
fn self_signed(folder: &Path, names: &[String]) -> Result<(PathBuf, PathBuf)> {
    let (cert, key) = (folder.join("cert.pem"), folder.join("key.pem"));
    if cert.is_file() && key.is_file() {
        return Ok((cert, key));
    }
    if names.is_empty() {
        bail!("A self-signed certificate needs at least one host name or address");
    }
    std::fs::create_dir_all(folder)?;
    let generated = rcgen::generate_simple_self_signed(names.to_vec()).context("generating the certificate")?;
    write_private(&key, generated.signing_key.serialize_pem().as_bytes())?;
    std::fs::write(&cert, generated.cert.pem())?;
    log::info!("Self-signed certificate created for {}", names.join(", "));
    Ok((cert, key))
}

/// Writes a file readable by its owner only.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension("tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, path)?;
    Ok(())
}

/// Before TLS on the HTTPS port: a connection that does not start with a TLS handshake is someone typing
/// `http://`. It gets a redirect to the same address over `https://` instead of a page of ciphertext.
#[derive(Clone, Copy, Debug, Default)]
pub struct RedirectPlainHttp;

impl<S: Send + 'static> axum_server::accept::Accept<tokio::net::TcpStream, S> for RedirectPlainHttp {
    type Stream = tokio::net::TcpStream;
    type Service = S;
    type Future = std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<(Self::Stream, S)>> + Send>>;

    fn accept(&self, stream: tokio::net::TcpStream, service: S) -> Self::Future {
        Box::pin(async move {
            let mut first = [0u8; 1];
            let peeked = tokio::time::timeout(std::time::Duration::from_secs(10), stream.peek(&mut first)).await;
            // 0x16: a TLS handshake record.
            if matches!(peeked, Ok(Ok(1))) && first[0] != 0x16 {
                redirect(stream).await;
                return Err(std::io::Error::other("plain HTTP on the HTTPS port, redirected"));
            }
            Ok((stream, service))
        })
    }
}

async fn redirect(mut stream: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
        match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buffer)).await {
            Ok(Ok(n)) if n > 0 => head.extend_from_slice(&buffer[..n]),
            _ => break,
        }
    }
    let head = String::from_utf8_lossy(&head);
    let path = head.split_whitespace().nth(1).filter(|p| p.starts_with('/')).unwrap_or("/");
    let host = head.lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim().to_string()))
        .filter(|h| h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c)));
    let response = match host {
        Some(host) => {
            // Only characters that cannot break the header.
            let path: String = path.chars().filter(|c| c.is_ascii_graphic()).collect();
            format!("HTTP/1.1 301 Moved Permanently\r\nLocation: https://{host}{path}\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n")
        }
        None => "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n\
                 This port speaks HTTPS: use https://\n".to_string(),
    };
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}
