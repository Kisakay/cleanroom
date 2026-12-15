//! Creating and unlocking a vault.

use cleanroom_vault::keys::Cost;
use cleanroom_vault::{Error, Vault, HEADER};

#[test]
fn both_slots_open_and_wrong_ones_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let (vault, words) = Vault::create(&root, Some(("day to day", Cost::TEST))).unwrap();
    let name = vault.encrypt_name(&[0; 16], "IMG_0001.JPG");
    drop(vault);

    let by_words = Vault::unlock_with_words(&root, words.as_str()).unwrap();
    assert_eq!(by_words.decrypt_name(&[0; 16], &name).unwrap(), "IMG_0001.JPG");
    let by_passphrase = Vault::unlock_with_passphrase(&root, "day to day").unwrap();
    assert_eq!(by_passphrase.decrypt_name(&[0; 16], &name).unwrap(), "IMG_0001.JPG");

    assert!(matches!(Vault::unlock_with_passphrase(&root, "day to night"), Err(Error::WrongKey)));
    let (_, other) = Vault::create(&dir.path().join("other"), None).unwrap();
    assert!(matches!(Vault::unlock_with_words(&root, other.as_str()), Err(Error::WrongKey)));
    assert!(matches!(Vault::unlock_with_words(&root, "abandon abandon"), Err(Error::Words(_))));
    assert!(Vault::create(&root, None).is_err(), "never over an existing vault");
}

#[test]
fn the_passphrase_can_change_or_go_and_the_words_stay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let (mut vault, words) = Vault::create(&root, None).unwrap();
    assert!(!Vault::has_passphrase(&root).unwrap());
    vault.set_passphrase(Some(("first", Cost::TEST))).unwrap();
    vault.set_passphrase(Some(("second", Cost::TEST))).unwrap();
    assert!(Vault::unlock_with_passphrase(&root, "first").is_err());
    assert!(Vault::unlock_with_passphrase(&root, "second").is_ok());
    vault.set_passphrase(None).unwrap();
    assert!(!Vault::has_passphrase(&root).unwrap());
    assert!(Vault::unlock_with_passphrase(&root, "second").is_err());
    assert!(Vault::unlock_with_words(&root, words.as_str()).is_ok());
}

#[test]
fn a_tampered_header_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let (vault, words) = Vault::create(&root, Some(("pass", Cost::TEST))).unwrap();
    drop(vault);
    let original = std::fs::read_to_string(root.join(HEADER)).unwrap();

    // Another public key: sealed imports would go to someone else.
    let mut header: serde_json::Value = serde_json::from_str(&original).unwrap();
    let (other, _) = Vault::create(&dir.path().join("other"), None).unwrap();
    header["kem_public"] = Vault::header(other.root()).unwrap().kem_public.into();
    std::fs::write(root.join(HEADER), serde_json::to_vec(&header).unwrap()).unwrap();
    assert!(matches!(Vault::unlock_with_words(&root, words.as_str()), Err(Error::Tampered(_))));

    // A weakened passphrase cost.
    let mut header: serde_json::Value = serde_json::from_str(&original).unwrap();
    header["slots"][1]["passes"] = 2.into();
    std::fs::write(root.join(HEADER), serde_json::to_vec(&header).unwrap()).unwrap();
    assert!(Vault::unlock_with_passphrase(&root, "pass").is_err());

    std::fs::write(root.join(HEADER), &original).unwrap();
    assert!(Vault::unlock_with_words(&root, words.as_str()).is_ok());
}
