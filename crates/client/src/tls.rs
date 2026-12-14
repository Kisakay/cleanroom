//! TLS for clients: the same TLS 1.3 + X25519MLKEM768 setup as the server, and two ways to trust a server.
//!
//! - A certificate from a public authority is checked against the Mozilla root store (`webpki-roots`).
//! - A self-signed certificate is pinned: its SHA-256 fingerprint, accepted once by the user, must match exactly
//!   on every connection. A changed certificate is refused, never silently trusted.

use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

/// SHA-256 of a certificate, colon-separated hex (same form as the server prints).
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn builder() -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 is supported")
}

/// Trusts public certificate authorities.
pub fn public_roots() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    builder().with_root_certificates(roots).with_no_client_auth()
}

/// Trusts exactly one certificate, by fingerprint.
pub fn pinned(fingerprint: &str) -> rustls::ClientConfig {
    let verifier = Pinned { fingerprint: fingerprint.to_uppercase(), provider: provider(), seen: None };
    builder().dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth()
}

/// Accepts any certificate and records its fingerprint: only to show it to the user before they decide to pin it.
/// Nothing but the public health check is ever sent over such a connection.
pub fn probe(seen: Arc<Mutex<Option<String>>>) -> rustls::ClientConfig {
    let verifier = Pinned { fingerprint: String::new(), provider: provider(), seen: Some(seen) };
    builder().dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth()
}

#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
    /// Probe mode: record the fingerprint and accept.
    seen: Option<Arc<Mutex<Option<String>>>>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(&self, end_entity: &CertificateDer<'_>, _intermediates: &[CertificateDer<'_>],
                          _server_name: &ServerName<'_>, _ocsp: &[u8], _now: UnixTime)
                          -> Result<ServerCertVerified, rustls::Error> {
        let actual = fingerprint(end_entity);
        if let Some(seen) = &self.seen {
            *seen.lock().unwrap() = Some(actual);
            return Ok(ServerCertVerified::assertion());
        }
        if actual == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "the server certificate changed (expected {}, got {actual}): refusing to connect", self.fingerprint
            )))
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct)
                              -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct)
                              -> Result<HandshakeSignatureValid, rustls::Error> {
        // The handshake signature proves the server holds the private key of the pinned certificate.
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}
