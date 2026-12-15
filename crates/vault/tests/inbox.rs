//! The sealed inbox: X-Wing (ML-KEM-768 + X25519).

use cleanroom_vault::{seal_into_inbox, Vault};

#[test]
fn sealed_files_open_only_with_the_vault_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let (vault, words) = Vault::create(&root, None).unwrap();
    drop(vault);

    // Locked: only the public key is used.
    let photo: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
    let sealed = seal_into_inbox(&root, "2026/12/IMG_0001.JPG", &mut photo.as_slice()).unwrap();
    let raw = std::fs::read(&sealed).unwrap();
    assert!(!raw.windows(32).any(|w| w == &photo[1000..1032]));
    assert!(!String::from_utf8_lossy(&raw).contains("IMG_0001"), "the destination is encrypted too");

    let vault = Vault::unlock_with_words(&root, words.as_str()).unwrap();
    assert_eq!(vault.sealed_files().unwrap(), std::slice::from_ref(&sealed));
    let opened = vault.open_sealed(std::fs::File::open(&sealed).unwrap()).unwrap();
    assert_eq!(opened.meta.path, "2026/12/IMG_0001.JPG");
    let mut out = Vec::new();
    opened.copy_to(&mut out).unwrap();
    assert_eq!(out, photo);

    // Another vault cannot open it.
    let (other, _) = Vault::create(&dir.path().join("other"), None).unwrap();
    assert!(other.open_sealed(std::fs::File::open(&sealed).unwrap()).is_err());

    // A flipped bit in the KEM ciphertext, the metadata or the content.
    for position in [10, 1150, raw.len() - 5] {
        let mut changed = raw.clone();
        changed[position] ^= 1;
        let path = dir.path().join("changed.sealed");
        std::fs::write(&path, &changed).unwrap();
        let result = vault.open_sealed(std::fs::File::open(&path).unwrap()).and_then(|s| s.copy_to(&mut Vec::new()));
        assert!(result.is_err(), "byte {position}");
    }
}
