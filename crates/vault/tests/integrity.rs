//! A vault on storage someone else controls (a NAS, a network share): one machine at a time, and files swapped, cut,
//! added or rolled back are refused. Skipped where FUSE is not available.

use cleanroom_vault::mount::mount;
use cleanroom_vault::{names, read_diriv, Vault};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn fuse() -> bool {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        let anchors = std::env::temp_dir().join(format!("cleanroom-integrity-anchors-{}", std::process::id()));
        // SAFETY: set once, before any vault reads them.
        unsafe {
            std::env::set_var("CLEANROOM_VAULT_ANCHORS", anchors);
            std::env::set_var("CLEANROOM_VAULT_LEASE_SETTLE_MS", "50");
            std::env::set_var("CLEANROOM_VAULT_LEASE_RENEW_MS", "200");
        }
    });
    let available = Path::new("/dev/fuse").exists()
        && std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("fusermount3").exists()));
    if !available {
        eprintln!("FUSE is not available here: skipped");
    }
    available
}

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    at: PathBuf,
    words: String,
}

impl Setup {
    fn new() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        let (_, words) = Vault::create(&root, None).unwrap();
        let at = dir.path().join("mnt");
        Setup { root, at, words: words.as_str().to_string(), _dir: dir }
    }

    fn mount(&self) -> cleanroom_vault::mount::Mounted {
        mount(self.unlock(), &self.at).unwrap()
    }

    fn unlock(&self) -> Vault {
        Vault::unlock_with_words(&self.root, &self.words).unwrap()
    }

    /// Where a file at the top of the library is stored.
    fn stored(&self, name: &str) -> PathBuf {
        let vault = self.unlock();
        let encoded = vault.encrypt_name(&read_diriv(&vault.data()).unwrap(), name);
        vault.data().join(names::on_disk(&encoded).0)
    }
}

fn rewrite_start(path: &Path, byte: u8) {
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&[byte; 100]).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn a_second_mount_is_refused_while_the_first_holds_the_lease() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    let other = setup.at.with_file_name("other-mnt");
    let refused = mount(setup.unlock(), &other).err().expect("the vault is in use");
    assert!(refused.to_string().contains("this vault is open on"), "{refused}");
    mounted.unmount().unwrap();
    // Given back on unmount.
    assert!(!setup.root.join("lease.json").exists());
    mount(setup.unlock(), &other).unwrap().unmount().unwrap();
}

#[test]
fn a_stale_lease_is_taken_over() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let old = r#"{"holder":"0000","host":"gone","pid":1,"renewed":1000}"#;
    fs::write(setup.root.join("lease.json"), old).unwrap();
    setup.mount().unmount().unwrap();
}

#[test]
fn losing_the_lease_makes_the_mount_read_only() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    fs::write(setup.at.join("before.txt"), b"fine").unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let theirs = format!(r#"{{"holder":"ffff","host":"other","pid":1,"renewed":{now}}}"#);
    fs::write(setup.root.join("lease.json"), &theirs).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let error = fs::write(setup.at.join("after.txt"), b"no").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EROFS), "{error}");
    // Reading still works, and the other machine's lease is left alone.
    assert_eq!(fs::read(setup.at.join("before.txt")).unwrap(), b"fine");
    mounted.unmount().unwrap();
    assert_eq!(fs::read_to_string(setup.root.join("lease.json")).unwrap(), theirs);
}

#[test]
fn swapped_cut_and_unknown_files_are_refused() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    fs::write(setup.at.join("a.jpg"), vec![b'a'; 3 * 4096]).unwrap();
    fs::write(setup.at.join("b.jpg"), vec![b'b'; 3 * 4096]).unwrap();
    fs::write(setup.at.join("c.jpg"), vec![b'c'; 3 * 4096]).unwrap();
    mounted.unmount().unwrap();

    let (a, b, c) = (setup.stored("a.jpg"), setup.stored("b.jpg"), setup.stored("c.jpg"));
    // a and b swapped; c cut at a block boundary; d a copy the vault never wrote.
    let temporary = a.with_extension("swap");
    fs::rename(&a, &temporary).unwrap();
    fs::rename(&b, &a).unwrap();
    fs::rename(&temporary, &b).unwrap();
    fs::copy(&c, setup.stored("d.jpg")).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&c).unwrap();
    file.set_len(20 + 2 * (4096 + 40)).unwrap();

    let mounted = setup.mount();
    for name in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"] {
        let error = fs::read(setup.at.join(name)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO), "{name}: {error}");
    }
    mounted.unmount().unwrap();
}

#[test]
fn an_older_version_of_a_rewritten_file_is_refused() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    fs::write(setup.at.join("catalogue.sqlite"), vec![b'1'; 3 * 4096]).unwrap();
    // Rewritten in place: tracked block by block from now on.
    rewrite_start(&setup.at.join("catalogue.sqlite"), b'2');
    mounted.unmount().unwrap();
    let stored = setup.stored("catalogue.sqlite");
    let older = fs::read(&stored).unwrap();

    let mounted = setup.mount();
    assert_eq!(fs::read(setup.at.join("catalogue.sqlite")).unwrap()[..100], [b'2'; 100]);
    rewrite_start(&setup.at.join("catalogue.sqlite"), b'3');
    mounted.unmount().unwrap();

    // The storage serves the older version: same id, same size, every block valid on its own.
    fs::write(&stored, &older).unwrap();
    let mounted = setup.mount();
    let error = fs::read(setup.at.join("catalogue.sqlite")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO), "{error}");
    mounted.unmount().unwrap();
}

#[test]
fn an_older_or_missing_manifest_is_refused() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    fs::write(setup.at.join("a.jpg"), b"first").unwrap();
    mounted.unmount().unwrap();
    let older = fs::read(setup.root.join("manifest.cleanroom")).unwrap();

    let mounted = setup.mount();
    fs::write(setup.at.join("b.jpg"), b"second").unwrap();
    mounted.unmount().unwrap();

    fs::write(setup.root.join("manifest.cleanroom"), &older).unwrap();
    let error = mount(setup.unlock(), &setup.at).err().expect("an older manifest");
    assert!(error.to_string().contains("older state"), "{error}");

    fs::remove_file(setup.root.join("manifest.cleanroom")).unwrap();
    let error = mount(setup.unlock(), &setup.at).err().expect("a missing manifest");
    assert!(error.to_string().contains("manifest"), "{error}");
}

#[test]
fn files_written_through_the_mount_open_again_after_a_remount() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    fs::create_dir_all(setup.at.join("2024/07")).unwrap();
    fs::write(setup.at.join("2024/07/a.jpg"), vec![7u8; 10_000]).unwrap();
    fs::write(setup.at.join("notes.txt"), b"x").unwrap();
    fs::rename(setup.at.join("notes.txt"), setup.at.join("2024/notes.txt")).unwrap();
    fs::rename(setup.at.join("2024"), setup.at.join("2025")).unwrap();
    fs::write(setup.at.join("gone.txt"), b"y").unwrap();
    fs::remove_file(setup.at.join("gone.txt")).unwrap();
    let file = fs::OpenOptions::new().write(true).open(setup.at.join("2025/07/a.jpg")).unwrap();
    file.set_len(5_000).unwrap();
    drop(file);
    mounted.unmount().unwrap();

    let mounted = setup.mount();
    assert_eq!(fs::read(setup.at.join("2025/07/a.jpg")).unwrap(), vec![7u8; 5_000]);
    assert_eq!(fs::read(setup.at.join("2025/notes.txt")).unwrap(), b"x");
    mounted.unmount().unwrap();
}

#[test]
fn small_writes_reach_the_vault_gathered() {
    if !fuse() {
        return;
    }
    let setup = Setup::new();
    let mounted = setup.mount();
    let before = cleanroom_vault::mount::write_requests();
    let mut file = fs::File::create(setup.at.join("catalogue.sqlite")).unwrap();
    // 100 pages written one by one, as SQLite does, then made durable.
    for page in 0..100u8 {
        file.write_all(&[page; 4096]).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    let requests = cleanroom_vault::mount::write_requests() - before;
    assert!(requests < 20, "{requests} write requests for 100 pages: the write-back cache is not on");
    let read = fs::read(setup.at.join("catalogue.sqlite")).unwrap();
    assert_eq!(read.len(), 409_600);
    assert!(read.chunks(4096).enumerate().all(|(i, page)| page.iter().all(|b| *b == i as u8)));
    mounted.unmount().unwrap();
}
