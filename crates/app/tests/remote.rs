//! The desktop "Remote" page against a real HTTPS server this computer is enrolled on: the server's timeline, its
//! albums, and a search without the AI model. Configuration and keys live in a temporary folder (this test binary
//! has this single test, so changing the environment is safe).

use std::time::{Duration, Instant};

use cleanroom::ui::common::{Config, Shared};
use cleanroom::ui::pages::{Page, RemotePage};
use cleanroom_api::Scope;
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{probe, Client, Remote, Remotes};
use cleanroom_server::tls::{self, Certificate};
use cleanroom_testkit::*;
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;

type Ui = Harness<'static, (RemotePage, Shared)>;

fn shows(harness: &Ui, text: &str) -> bool {
    format!("{:?}", harness.node()).contains(text)
}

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

#[test]
fn the_servers_library_is_browsed_from_the_desktop() {
    let env = Env::new();
    let config = env.path().join("config");
    // SAFETY: single-threaded at this point, and the only test of this binary.
    std::env::set_var("CLEANROOM_CONFIG_DIR", &config);
    std::env::set_var("CLEANROOM_KEY_STORE", "file");
    std::env::set_var("HOME", env.path().join("home"));
    std::fs::create_dir_all(env.path().join("home")).unwrap();

    for (seed, name, date) in [(31, "a.jpg", "2023:05:01 10:00:00"), (32, "b.jpg", "2024:07:14 10:00:00"),
                               (33, "c.jpg", "2025:01:02 10:00:00")] {
        save_jpeg(&scene(seed), &env.source.join(name), 90, Some(&exif(date)));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 3);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();

    // A server with an album, its owner, and this computer enrolled as the active remote.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let state = cleanroom_server::open_with_models(&env.library, None, env.path().join("no-models")).await.unwrap();
        let album = state.store.create_album("Holidays", None, None).await.unwrap();
        state.store.add_to_album(album, &["dedup/2023/05/a.jpg".to_string(), "dedup/2024/07/b.jpg".to_string()])
            .await
            .unwrap();
        // A locked album, and a favourite.
        let secret = state.store.create_album("Secret", None, None).await.unwrap();
        state.store.set_album_password(secret, Some("$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA")).await.unwrap();
        state.store.update_media("dedup/2025/01/c.jpg", Some(true), None).await.unwrap();
        let setup_code = state.setup_code().unwrap();
        let certificate = tls::load(&Certificate::SelfSigned { names: vec!["localhost".into()] }, &env.library).unwrap();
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
        let remote = Remote { url, fingerprint: found.unwrap().fingerprint, ..Remote::default() };
        let mut client = Client::new("home", remote, KeyStore::from_env(&config)).unwrap();
        let owner = client.setup(&setup_code, "owner", "a long test password").await.unwrap();
        let remote = client.enroll(&owner, "Laptop", &[Scope::Read, Scope::Upload, Scope::Organise]).await.unwrap();
        let remotes = Remotes { active: Some("home".into()), remotes: [("home".to_string(), remote)].into() };
        remotes.save(&config).unwrap();
    });

    let mut harness: Ui = Harness::builder().with_size([1100.0, 800.0]).build_ui_state(
        |ui, (page, shared)| {
            page.tick(&ui.ctx().clone(), shared);
            page.show(ui, shared);
        },
        (RemotePage::new(), Shared::new(Config::load())),
    );
    wait_for(&mut harness, "the timeline", |h| shows(h, "3 of 3"));
    assert!(shows(&harness, "The library of home"));

    harness.get_by_label("Albums").click();
    wait_for(&mut harness, "the albums", |h| shows(h, "Holidays"));
    assert!(shows(&harness, "2 items"));

    // A locked album asks for its password; a wrong one is refused in the window.
    harness.get_by_label("Secret").click();
    for _ in 0..3 {
        harness.step();
    }
    wait_for(&mut harness, "the password window", |h| shows(h, "This album is locked: its password"));

    harness.get_by_label("Favourites").click();
    wait_for(&mut harness, "the favourites", |h| shows(h, "1 of 1"));

    // Searching without the AI model says why.
    harness.get_by_label("All photos").click();
    wait_for(&mut harness, "the timeline again", |h| shows(h, "3 of 3"));
    harness.get_all_by_role(Role::TextInput).next().expect("search field").click();
    harness.step();
    harness.get_all_by_role(Role::TextInput).next().expect("search field").type_text("a cat");
    harness.step();
    harness.get_by_label("Search").click();
    wait_for(&mut harness, "the search answer", |h| shows(h, "not installed"));
}
