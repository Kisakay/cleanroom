//! A real client against a real HTTPS server: first contact and pinning, owner setup, device enrollment, hybrid
//! device sign-in, scoped calls, and a changed certificate refused.

use cleanroom_api::{JobKind, JobRequest, MediaQuery, Scope};
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{probe, Client, Remote, Remotes};
use cleanroom_server::tls::{self, Certificate};
use cleanroom_testkit::*;

const PASSWORD: &str = "a long test password";

async fn https_server(env: &Env) -> (String, String, String, tokio::sync::oneshot::Sender<()>) {
    let state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
    let setup_code = state.setup_code().unwrap();
    let certificate = tls::load(&Certificate::SelfSigned { names: vec!["localhost".into()] }, &env.library).unwrap();
    let fingerprint = certificate.fingerprint.clone();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(cleanroom_server::serve(state, format!("127.0.0.1:{port}").parse().unwrap(), Some(certificate),
                                         async { let _ = stopped.await; }));
    let url = format!("https://localhost:{port}");
    for _ in 0..100 {
        if probe(&url).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    (url, fingerprint, setup_code, stop)
}

#[tokio::test]
async fn first_contact_enrollment_and_device_sign_in() {
    let env = Env::new();
    save(&scene(3), &env.source.join("photo.png"));
    let (url, fingerprint, setup_code, stop) = https_server(&env).await;
    let keys = KeyStore::Files(env.path().join("client-keys"));

    let first = probe(&url).await.unwrap();
    assert_eq!(first.fingerprint.as_deref(), Some(fingerprint.as_str()), "the self-signed certificate is shown");
    assert_eq!(first.health.status, "ok");

    let remote = Remote { url: url.clone(), fingerprint: first.fingerprint, ..Remote::default() };
    let mut client = Client::new("home", remote, keys.clone()).unwrap();
    let password_session = client.setup(&setup_code, "owner", PASSWORD).await.unwrap();
    let remote = client.enroll(&password_session, "Laptop", &[Scope::Read, Scope::Upload]).await.unwrap();
    assert!(remote.device_id.is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = std::fs::read_dir(env.path().join("client-keys")).unwrap().next().unwrap().unwrap().path();
        assert_eq!(std::fs::metadata(key).unwrap().permissions().mode() & 0o777, 0o600, "private key file");
    }

    // Later runs: a new client from the saved remote signs in with its key only.
    let client = Client::new("home", remote.clone(), keys.clone()).unwrap();
    let session = client.device_session().await.unwrap();
    assert_eq!(session.scopes, [Scope::Read, Scope::Upload]);
    assert_eq!(client.stats(&session).await.unwrap().media, 0);
    let job = client
        .submit(&session, &JobRequest { kind: JobKind::Import, source: Some(env.source.display().to_string()),
                                        sensitivity: None, priority: 0 })
        .await
        .unwrap();
    let mut done = client.job(&session, job.id).await.unwrap();
    for _ in 0..200 {
        if done.state.is_final() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        done = client.job(&session, job.id).await.unwrap();
    }
    assert_eq!(done.state, cleanroom_api::JobState::Done, "{:?}", done.error);
    assert_eq!(client.media(&session, &MediaQuery::default()).await.unwrap().total, 1);
    let verify = JobRequest { kind: JobKind::Verify, source: None, sensitivity: None, priority: 0 };
    let refused = client.submit(&session, &verify).await.unwrap_err();
    assert!(refused.to_string().contains("organise"), "{refused:#}");

    // Forgetting the key signs this computer out.
    client.forget_key();
    assert!(client.device_session().await.is_err());
    stop.send(()).unwrap();
}

#[tokio::test]
async fn a_changed_certificate_is_refused() {
    let env = Env::new();
    let (url, _, _, stop) = https_server(&env).await;
    let wrong = "00:".repeat(31) + "00";
    let remote = Remote { url, fingerprint: Some(wrong), ..Remote::default() };
    let client = Client::new("home", remote, KeyStore::Files(env.path().join("keys"))).unwrap();
    let error = client.health().await.unwrap_err();
    assert!(format!("{error:#}").contains("certificate changed"), "{error:#}");
    stop.send(()).unwrap();
}

#[test]
fn plain_http_is_for_this_computer_only() {
    let keys = KeyStore::Files(std::env::temp_dir());
    for url in ["http://192.168.1.20:8740", "ftp://example.com", "example.com"] {
        let remote = Remote { url: url.into(), ..Remote::default() };
        assert!(Client::new("x", remote, keys.clone()).is_err(), "{url}");
    }
    let local = Remote { url: "http://127.0.0.1:8740".into(), ..Remote::default() };
    assert!(Client::new("local", local, keys).is_ok());
}

#[test]
fn remotes_are_saved_and_picked() {
    let folder = tempfile::tempdir().unwrap();
    let mut remotes = Remotes::load(folder.path()).unwrap();
    assert!(remotes.pick(None).is_err(), "nothing chosen yet");
    remotes.remotes.insert("home".into(), Remote { url: "https://photos.example".into(), ..Remote::default() });
    remotes.active = Some("home".into());
    remotes.save(folder.path()).unwrap();
    let loaded = Remotes::load(folder.path()).unwrap();
    assert_eq!(loaded, remotes);
    assert_eq!(loaded.pick(None).unwrap().0, "home");
    assert!(loaded.pick(Some("nas")).is_err());
}
