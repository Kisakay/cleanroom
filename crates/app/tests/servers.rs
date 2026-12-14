//! The desktop "Servers" page, driven through its accessibility tree against a real HTTPS server: adding a
//! server and confirming its self-signed certificate, signing in (the computer is enrolled), starting a job, and
//! signing out. Configuration and keys live in a temporary folder (this test binary has this single test, so
//! changing the environment is safe).

use std::time::{Duration, Instant};

use cleanroom::ui::common::{Config, Shared};
use cleanroom::ui::pages::{Page, ServersPage};
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{probe, Client, Remote, Remotes};
use cleanroom_server::tls::{self, Certificate};
use cleanroom_testkit::Env;
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;

const PASSWORD: &str = "a long test password";

type Ui = Harness<'static, (ServersPage, Shared)>;

/// Steps the window until `found` holds (network answers arrive on other threads).
fn wait_for(harness: &mut Ui, what: &str, found: impl Fn(&Ui) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        harness.step();
        if found(harness) {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    panic!("timed out waiting for {what}");
}

/// Whether some text on screen (label or value of any node) contains `text`.
fn shows(harness: &Ui, text: &str) -> bool {
    format!("{:?}", harness.node()).contains(text)
}

/// Types into the `index`-th field of this role (`TextInput`, or `PasswordInput` for a password).
fn type_into(harness: &mut Ui, role: Role, index: usize, text: &str) {
    harness.get_all_by_role(role).nth(index).expect("field").click();
    harness.step();
    harness.get_all_by_role(role).nth(index).expect("field").type_text(text);
    harness.step();
}

fn click(harness: &mut Ui, label: &str) {
    harness.get_by_label(label).click();
    harness.step();
}

#[test]
fn add_trust_sign_in_run_a_job_and_sign_out() {
    let env = Env::new();
    let config = env.path().join("config");
    // SAFETY: single-threaded at this point, and the only test of this binary.
    std::env::set_var("CLEANROOM_CONFIG_DIR", &config);
    std::env::set_var("CLEANROOM_KEY_STORE", "file");
    std::env::set_var("HOME", env.path().join("home"));
    std::fs::create_dir_all(env.path().join("home")).unwrap();

    // A real server over HTTPS with a self-signed certificate, and its owner account.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (url, fingerprint) = runtime.block_on(async {
        let state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
        let setup_code = state.setup_code().unwrap();
        let certificate = tls::load(&Certificate::SelfSigned { names: vec!["localhost".into()] }, &env.library).unwrap();
        let fingerprint = certificate.fingerprint.clone();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        tokio::spawn(cleanroom_server::serve(state, format!("127.0.0.1:{port}").parse().unwrap(), Some(certificate),
                                             std::future::pending::<()>()));
        let url = format!("https://localhost:{port}");
        let mut found = None;
        for _ in 0..100 {
            if let Ok(first) = probe(&url).await {
                found = Some(first);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let remote = Remote { url: url.clone(), fingerprint: found.unwrap().fingerprint, ..Remote::default() };
        let client = Client::new("setup", remote, KeyStore::Files(env.path().join("setup-keys"))).unwrap();
        client.setup(&setup_code, "owner", PASSWORD).await.unwrap();
        (url, fingerprint)
    });

    let mut harness: Ui = Harness::builder().with_size([1000.0, 900.0]).build_ui_state(
        |ui, (page, shared)| {
            page.tick(&ui.ctx().clone(), shared);
            page.show(ui, shared);
        },
        (ServersPage::new(), Shared::new(Config::load())),
    );
    for _ in 0..5 {
        harness.step(); // the scroll area measures its content over the first frames
    }
    assert!(shows(&harness, "No server yet"));

    // Add it: the certificate fingerprint is shown and must be confirmed.
    type_into(&mut harness, Role::TextInput, 0, "home");
    type_into(&mut harness, Role::TextInput, 1, url.trim_start_matches("https://"));
    click(&mut harness, "Add");
    wait_for(&mut harness, "the certificate question", |h| shows(h, "self-signed certificate"));
    assert!(shows(&harness, &fingerprint), "the fingerprint to compare is on screen");
    click(&mut harness, "They match: trust it");
    let saved = Remotes::load(&config).unwrap();
    assert_eq!(saved.active.as_deref(), Some("home"));
    assert_eq!(saved.remotes["home"].fingerprint.as_deref(), Some(fingerprint.as_str()), "the certificate is pinned");
    assert!(shows(&harness, "Sign in to home"));

    // Sign in once with the password: the computer gets its own key.
    type_into(&mut harness, Role::TextInput, 2, "owner");
    type_into(&mut harness, Role::PasswordInput, 0, PASSWORD);
    click(&mut harness, "Sign in");
    wait_for(&mut harness, "the server's library", |h| shows(h, "Cleanroom ") && shows(h, "pairs to review"));
    let saved = Remotes::load(&config).unwrap();
    assert!(saved.remotes["home"].device_id.is_some(), "this computer is enrolled");
    assert_eq!(saved.remotes["home"].username.as_deref(), Some("owner"));

    // Start a job on the server with the device key.
    click(&mut harness, "Check integrity");
    wait_for(&mut harness, "the queued job", |h| shows(h, "queued on the server"));
    wait_for(&mut harness, "the job list", |h| shows(h, "\"verify\""));

    click(&mut harness, "Sign out");
    let saved = Remotes::load(&config).unwrap();
    assert!(saved.remotes["home"].device_id.is_none());
    wait_for(&mut harness, "the sign-in form again", |h| shows(h, "Sign in to home"));
}
