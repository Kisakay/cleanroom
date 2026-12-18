//! The vault mounted with FUSE. Skipped where FUSE is not available.

use cleanroom_vault::content::{blocks_decrypted, BLOCK};
use cleanroom_vault::mount::mount;
use cleanroom_vault::{seal_into_inbox, Vault};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Anchors in a folder of the test's own (not the user's ~/.local/state), and a short lease settle.
fn test_environment() {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        let anchors = std::env::temp_dir().join(format!("cleanroom-vault-anchors-{}", std::process::id()));
        // SAFETY: set once, before the vault reads them, in tests that do not read them concurrently.
        unsafe {
            std::env::set_var("CLEANROOM_VAULT_ANCHORS", anchors);
            std::env::set_var("CLEANROOM_VAULT_LEASE_SETTLE_MS", "50");
        }
    });
}

fn fuse() -> bool {
    test_environment();
    let available = Path::new("/dev/fuse").exists()
        && std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("fusermount3").exists()));
    if !available {
        eprintln!("FUSE is not available here: skipped");
    }
    available
}

/// Every file under `root`, raw.
fn raw_files(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    out
}

#[test]
fn no_plaintext_on_disk_and_files_survive_a_remount() {
    if !fuse() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let at = dir.path().join("mnt");
    let (vault, words) = Vault::create(&root, None).unwrap();
    let mounted = mount(vault, &at).unwrap();

    let marker = "CLEANROOM-SECRET-MARKER";
    let long_name = format!("{}.jpg", "very long name ".repeat(14));
    fs::create_dir_all(at.join("2026/12 Lisbon")).unwrap();
    fs::write(at.join("2026/12 Lisbon/IMG_0001.JPG"), marker.repeat(1000)).unwrap();
    fs::write(at.join("2026").join(&long_name), b"long").unwrap();
    fs::write(at.join("empty.txt"), b"").unwrap();
    let mut append = fs::OpenOptions::new().create(true).append(true).open(at.join("log.txt")).unwrap();
    for i in 0..500 {
        writeln!(append, "line {i} {marker}").unwrap();
    }
    drop(append);
    fs::rename(at.join("2026/12 Lisbon"), at.join("2026/12 Porto")).unwrap();
    fs::rename(at.join("2026/12 Porto/IMG_0001.JPG"), at.join("2026/12 Porto/first.jpg")).unwrap();
    fs::create_dir(at.join("gone")).unwrap();
    fs::write(at.join("gone/x"), b"x").unwrap();
    assert!(fs::remove_dir(at.join("gone")).is_err(), "not empty");
    fs::remove_file(at.join("gone/x")).unwrap();
    fs::remove_dir(at.join("gone")).unwrap();

    let mut listing: Vec<String> =
        fs::read_dir(at.join("2026")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    listing.sort();
    assert_eq!(listing, vec!["12 Porto".to_string(), long_name.clone()]);
    assert_eq!(fs::metadata(at.join("2026/12 Porto/first.jpg")).unwrap().len(), (marker.len() * 1000) as u64);

    // Nothing readable on disk: no content, no names.
    for (path, bytes) in raw_files(&root) {
        let text = String::from_utf8_lossy(&bytes);
        for needle in [marker, "IMG_0001", "Lisbon", "Porto", "first.jpg", "very long name", "line 1"] {
            assert!(!text.contains(needle), "{needle} in {}", path.display());
            assert!(!path.to_string_lossy().contains(needle), "{needle} in the path {}", path.display());
        }
    }

    mounted.unmount().unwrap();
    assert!(fs::read_dir(&at).unwrap().next().is_none(), "nothing left at the mount point");

    let mounted = mount(Vault::unlock_with_words(&root, words.as_str()).unwrap(), &at).unwrap();
    assert_eq!(fs::read_to_string(at.join("2026/12 Porto/first.jpg")).unwrap(), marker.repeat(1000));
    assert_eq!(fs::read(at.join("2026").join(&long_name)).unwrap(), b"long");
    assert_eq!(fs::read_to_string(at.join("log.txt")).unwrap().lines().count(), 500);
    assert_eq!(fs::read(at.join("empty.txt")).unwrap(), b"");
    mounted.unmount().unwrap();
}

#[test]
fn sqlite_works_on_the_mount() {
    if !fuse() || std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (vault, _) = Vault::create(&dir.path().join("vault"), None).unwrap();
    let at = dir.path().join("mnt");
    let mounted = mount(vault, &at).unwrap();
    let script = r#"
import sqlite3, sys
db = sqlite3.connect(sys.argv[1] + "/library.db")
db.execute("PRAGMA journal_mode=WAL")
db.execute("CREATE TABLE media (id INTEGER PRIMARY KEY, path TEXT, data BLOB)")
for batch in range(20):
    with db:
        db.executemany("INSERT INTO media (path, data) VALUES (?, randomblob(700))",
                       [(f"photo-{batch}-{i}.jpg",) for i in range(250)])
with db:
    db.execute("DELETE FROM media WHERE id % 3 = 0")
    db.execute("UPDATE media SET path = path || '.moved' WHERE id % 5 = 0")
db.execute("VACUUM")
print(db.execute("PRAGMA integrity_check").fetchone()[0], db.execute("SELECT COUNT(*) FROM media").fetchone()[0])
"#;
    let out = std::process::Command::new("python3").args(["-I", "-c", script]).arg(&at).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok 3334", "{}", String::from_utf8_lossy(&out.stderr));
    mounted.unmount().unwrap();
}

#[test]
fn a_read_from_the_middle_of_a_big_video_decrypts_only_those_blocks() {
    if !fuse() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let (vault, words) = Vault::create(&root, None).unwrap();
    let at = dir.path().join("mnt");
    let mounted = mount(vault, &at).unwrap();
    let size = 64 << 20;
    let mut video = fs::File::create(at.join("clip.mp4")).unwrap();
    let chunk: Vec<u8> = (0..(1 << 20)).map(|i: u32| (i % 251) as u8).collect();
    for _ in 0..(size >> 20) {
        video.write_all(&chunk).unwrap();
    }
    drop(video);
    mounted.unmount().unwrap();

    // A fresh mount, so the kernel has nothing cached.
    let mounted = mount(Vault::unlock_with_words(&root, words.as_str()).unwrap(), &at).unwrap();
    let before = blocks_decrypted();
    let mut video = fs::File::open(at.join("clip.mp4")).unwrap();
    video.seek(SeekFrom::Start(40 << 20)).unwrap();
    let mut middle = vec![0u8; 1 << 20];
    video.read_exact(&mut middle).unwrap();
    let decrypted = blocks_decrypted() - before;
    assert_eq!(middle, chunk, "the bytes at 40 MiB");
    let read_blocks = (1 << 20) / BLOCK;
    let whole_file = size / BLOCK;
    // The kernel reads ahead a little; it never comes close to the whole file.
    assert!(decrypted >= read_blocks && decrypted < read_blocks * 4, "{decrypted} blocks decrypted out of {whole_file}");
    eprintln!("{decrypted} blocks decrypted out of {whole_file} for a 1 MiB read at 40 MiB");
    drop(video);
    mounted.unmount().unwrap();
}

#[test]
fn files_sealed_while_locked_come_in_at_the_next_unlock() {
    if !fuse() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let (vault, words) = Vault::create(&root, None).unwrap();
    let at = dir.path().join("mnt");
    let mounted = mount(vault, &at).unwrap();
    fs::create_dir_all(at.join("2026/12")).unwrap();
    fs::write(at.join("2026/12/IMG_0001.JPG"), b"already here").unwrap();
    mounted.unmount().unwrap();

    seal_into_inbox(&root, "2026/12/IMG_0001.JPG", &mut &b"sealed while locked"[..]).unwrap();
    seal_into_inbox(&root, "2027/01/IMG_0002.JPG", &mut &b"second"[..]).unwrap();
    // Sealing needs no key, so it cannot be trusted to check anything: the importer does.
    seal_into_inbox(&root, "../escape.jpg", &mut &b"x"[..]).unwrap();

    let mounted = mount(Vault::unlock_with_words(&root, words.as_str()).unwrap(), &at).unwrap();
    let report = mounted.import_sealed().unwrap();
    assert_eq!((report.imported, report.rejected), (2, 1), "a destination outside the library is set aside");
    assert!(!dir.path().join("escape.jpg").exists() && !root.join("escape.jpg").exists());
    assert_eq!(fs::read(at.join("2026/12/IMG_0001.JPG")).unwrap(), b"already here");
    assert_eq!(fs::read(at.join("2026/12/IMG_0001 (1).JPG")).unwrap(), b"sealed while locked");
    assert_eq!(fs::read(at.join("2027/01/IMG_0002.JPG")).unwrap(), b"second");
    assert!(mounted.vault().sealed_files().unwrap().is_empty());
    mounted.unmount().unwrap();
}
