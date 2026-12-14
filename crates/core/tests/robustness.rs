//! Robustness: damaged files, protected archives, interrupted work and odd inputs.

use std::path::Path;
use std::sync::{Arc, Mutex};

use cleanroom_testkit::*;
use cleanroom_core::sorter::{PasswordProvider, PhotoSorter, SorterOptions};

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

