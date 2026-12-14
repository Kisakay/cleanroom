//! Robustness: damaged files, protected archives, interrupted work and odd inputs.
//!
//! The settings and instance-lock tests change HOME / XDG_RUNTIME_DIR: so as never to touch the user's real
//! files (nor change the environment of a multi-threaded process), they run themselves again in an isolated
//! subprocess that only executes the matching `child_*` part.
mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::*;
use cleanroom::core::sorter::{PasswordProvider, PhotoSorter, SorterOptions};

const CHILD: &str = "CLEANROOM_TEST_CHILD";

/// Runs this test binary again on a single test, with the given environment.
fn in_child(test: &str, env: &[(&str, &Path)]) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args([test, "--exact", "--nocapture", "--test-threads=1"]).env(CHILD, test);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    assert!(stdout.contains("1 passed"), "{stdout}");
}

fn is_child(test: &str) -> bool {
    std::env::var(CHILD).is_ok_and(|v| v == test)
}

#[test]
fn config_is_atomic_merged_and_recovers() {
    let env = Env::new();
    let home = env.path().join("home");
    in_child("child_config", &[("HOME", &home), ("XDG_STATE_HOME", &env.path().join("state"))]);
}

#[test]
fn child_config() {
    if !is_child("child_config") {
        return; // only meaningful in the isolated subprocess
    }
    use cleanroom::ui::common::Config;
    let home = cleanroom::core::util::home_dir().unwrap();
    let (mut first, mut second) = (Config::load(), Config::load());
    first.set("library", "/photos/Camera");
    second.set("page", "2"); // another instance must not erase the library
    let data: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".cleanroom.json")).unwrap()).unwrap();
    assert_eq!(data, serde_json::json!({"library": "/photos/Camera", "page": "2"}));
    std::fs::write(home.join(".cleanroom.json"), "{ truncated").unwrap();
    assert_eq!(Config::load().get("library"), "/photos/Camera"); // backup copy
}

#[test]
fn declined_archive_is_not_asked_again() {
    let env = Env::new();
    let inner = env.path().join("secret.jpg");
    save_jpeg(&scene(8), &inner, 90, None);
    aes_zip(&env.source.join("private.zip"), "secret.jpg", &std::fs::read(&inner).unwrap(), "kitten");
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = asked.clone();
    let provider: PasswordProvider = Arc::new(move |archive: &Path, _retry: bool| {
        log.lock().unwrap().push(archive.file_name().unwrap().to_string_lossy().into_owned());
        None // the user cancels
    });
    for _ in 0..2 {
        let options = SorterOptions { password_provider: Some(provider.clone()), ..SorterOptions::default() };
        let mut sorter = PhotoSorter::with_options(&env.library, options).unwrap();
        sorter.process(&env.source, false, false, false, false).unwrap();
    }
    assert_eq!(*asked.lock().unwrap(), ["private.zip"]); // asked only once
    let provider: PasswordProvider = Arc::new(|_: &Path, _: bool| Some("kitten".into()));
    let options = SorterOptions { password_provider: Some(provider), ..SorterOptions::default() };
    let mut sorter = PhotoSorter::with_options(&env.library, options).unwrap();
    assert_eq!(sorter.retry_protected_archives().unwrap(), 1);
    assert_eq!(sorter.process(&env.source, false, false, false, false).unwrap()["unique"], 1);
}

#[test]
fn single_instance_lock() {
    let env = Env::new();
    in_child("child_single_instance_lock", &[("XDG_RUNTIME_DIR", env.path()), ("HOME", &env.path().join("home"))]);
}

#[test]
fn child_single_instance_lock() {
    if !is_child("child_single_instance_lock") {
        return;
    }
    let folder = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    assert!(cleanroom::ui::tray::acquire_instance_lock());
    let second = std::thread::spawn(move || {
        use fs4::fs_std::FileExt;
        let handle = std::fs::OpenOptions::new().create(true).append(true).read(true)
            .open(folder.join("cleanroom-instance.lock")).unwrap();
        handle.try_lock_exclusive().unwrap_or(false)
    })
    .join()
    .unwrap();
    assert!(!second);
}
