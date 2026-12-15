//! HTTPS over a real socket: TLS 1.3 with the hybrid post-quantum key exchange, network binding, security headers
//! and the self-signed certificate kept across restarts.

use std::sync::Arc;

use cleanroom_server::tls::{self, Certificate};
use cleanroom_testkit::*;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn self_signed() -> Certificate {
    Certificate::SelfSigned { names: vec!["localhost".into(), "127.0.0.1".into()] }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A TLS client trusting only the server's self-signed certificate.
fn client(env: &Env, versions: &[&'static rustls::SupportedProtocolVersion]) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(env.library.join(".cleanroom/tls/cert.pem")).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(tls::provider())
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

async fn connect(connector: &tokio_rustls::TlsConnector, port: u16)
                 -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let mut last = None;
    for _ in 0..100 {
        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            Ok(tcp) => return connector.connect(ServerName::try_from("localhost").unwrap(), tcp).await,
            Err(error) => last = Some(error),
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err(last.unwrap())
}

#[tokio::test]
async fn https_with_post_quantum_key_exchange_on_all_interfaces() {
    let env = Env::new();
    let state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
    let certificate = tls::load(&self_signed(), &env.library).unwrap();
    let port = free_port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(cleanroom_server::serve(state, format!("0.0.0.0:{port}").parse().unwrap(), Some(certificate),
                                                      async { let _ = stopped.await; }));

    let mut stream = connect(&client(&env, &[&rustls::version::TLS13]), port).await.unwrap();
    let (_, connection) = stream.get_ref();
    assert_eq!(connection.protocol_version(), Some(rustls::ProtocolVersion::TLSv1_3));
    let group = connection.negotiated_key_exchange_group().unwrap().name();
    assert_eq!(group, rustls::NamedGroup::X25519MLKEM768, "hybrid post-quantum key exchange");

    stream.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let lower = response.to_lowercase();
    assert!(lower.starts_with("http/1.1 200"), "{response}");
    for header in ["strict-transport-security: max-age=31536000", "x-content-type-options: nosniff",
                   "referrer-policy: no-referrer", "x-frame-options: deny"] {
        assert!(lower.contains(header), "{header} missing:\n{response}");
    }

    assert!(connect(&client(&env, &[&rustls::version::TLS12]), port).await.is_err(), "TLS 1.2 is refused");

    // Typing http:// on the HTTPS port: a redirect, not ciphertext.
    let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    plain.write_all(b"GET /gallery?x=1 HTTP/1.1\r\nHost: 10.8.0.10:18751\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    plain.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 301"), "{answer}");
    assert!(answer.contains("Location: https://10.8.0.10:18751/gallery?x=1\r\n"), "{answer}");
    let mut hostile = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    hostile.write_all(b"GET / HTTP/1.1\r\nHost: evil.example/\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    hostile.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 400"), "a host that could break the header is not echoed: {answer}");
    // And HTTPS still works after them.
    assert!(connect(&client(&env, &[&rustls::version::TLS13]), port).await.is_ok());

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn plain_http_here_and_https_on_a_second_address_that_comes_up_late() {
    let env = Env::new();
    let state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
    let certificate = tls::load(&self_signed(), &env.library).unwrap();
    let (plain, secure) = (free_port(), free_port());
    // The second address is taken when the server starts, as a VPN address that is not up yet would be missing.
    let squatter = std::net::TcpListener::bind(("0.0.0.0", secure)).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(cleanroom_server::serve_also(
        state, format!("127.0.0.1:{plain}").parse().unwrap(), None,
        Some((format!("0.0.0.0:{secure}").parse().unwrap(), certificate)), async { let _ = stopped.await; }));

    // The local listener works at once.
    let mut tcp = None;
    for _ in 0..100 {
        if let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", plain)).await {
            tcp = Some(stream);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let mut tcp = tcp.unwrap();
    tcp.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut response = String::new();
    tcp.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    // Once the address is free, the HTTPS listener comes up by itself (it tries every 15 seconds).
    drop(squatter);
    let mut secured = None;
    for _ in 0..40 {
        if let Ok(stream) = connect(&client(&env, &[&rustls::version::TLS13]), secure).await {
            secured = Some(stream);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let mut stream = secured.expect("HTTPS came up");
    stream.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[test]
fn self_signed_certificate_is_kept_and_its_key_is_private() {
    let env = Env::new();
    let first = tls::load(&self_signed(), &env.library).unwrap();
    let second = tls::load(&self_signed(), &env.library).unwrap();
    assert_eq!(first.fingerprint, second.fingerprint, "same certificate after a restart");
    assert_eq!(first.fingerprint.split(':').count(), 32, "SHA-256");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(env.library.join(".cleanroom/tls/key.pem")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "private key readable by its owner only");
    }
}

#[test]
fn provided_certificate_must_match_its_key() {
    let env = Env::new();
    let (a, b) = (rcgen::generate_simple_self_signed(vec!["a".into()]).unwrap(),
                  rcgen::generate_simple_self_signed(vec!["b".into()]).unwrap());
    let (cert, key) = (env.path().join("cert.pem"), env.path().join("key.pem"));
    std::fs::write(&cert, a.cert.pem()).unwrap();
    std::fs::write(&key, b.signing_key.serialize_pem()).unwrap();
    let error = tls::load(&Certificate::Files { cert, key }, &env.library).err().expect("mismatched key refused");
    assert!(format!("{error:#}").contains("do not match"), "{error:#}");
}
