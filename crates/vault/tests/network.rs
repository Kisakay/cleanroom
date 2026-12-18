//! The vault on a network share: run with `CLEANROOM_VAULT_NETWORK_DIR=<an empty folder on NFS, SMB or sshfs>`
//! (skipped otherwise). Checks that everything a library needs works there (photos, SQLite in WAL mode, renames,
//! a read from the middle of a video, a remount), that the lease and the manifest hold, and prints how long each
//! step took, to judge whether the share is fast enough:
//!
//! ```sh
//! sshfs nas:/srv/test /tmp/share && CLEANROOM_VAULT_NETWORK_DIR=/tmp/share \
//!   cargo test -p cleanroom-vault --test network -- --nocapture
//! ```

use cleanroom_vault::mount::mount;
use cleanroom_vault::{names, read_diriv, Vault};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn share() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("CLEANROOM_VAULT_NETWORK_DIR")?);
    let fuse = Path::new("/dev/fuse").exists()
        && std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("fusermount3").exists()));
    if !fuse {
        eprintln!("FUSE is not available here: skipped");
        return None;
    }
    Some(dir)
}

struct Timings(Vec<(String, f64)>);

impl Timings {
    fn time<T>(&mut self, what: &str, step: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let out = step();
        let seconds = start.elapsed().as_secs_f64();
        // Printed as it goes: on a slow share the whole run takes long.
        eprintln!("  {what:<52} {seconds:>8.2} s");
        self.0.push((what.to_string(), seconds));
        out
    }

    fn print(&self) {
        eprintln!("\nVault on {}:", std::env::var("CLEANROOM_VAULT_NETWORK_DIR").unwrap_or_default());
        for (what, seconds) in &self.0 {
            eprintln!("  {what:<52} {seconds:>8.2} s");
        }
    }
}

const SQLITE: &str = r#"
import sqlite3, sys
db = sqlite3.connect(sys.argv[1] + "/.cleanroom/catalogue.sqlite")
db.execute("PRAGMA journal_mode=WAL")
db.execute("CREATE TABLE IF NOT EXISTS media (id INTEGER PRIMARY KEY, path TEXT, data BLOB)")
for batch in range(20):
    with db:
        db.executemany("INSERT INTO media (path, data) VALUES (?, randomblob(700))",
                       [(f"photo-{batch}-{i}.jpg",) for i in range(250)])
with db:
    db.execute("UPDATE media SET path = path || '.moved' WHERE id % 2 = 0")
assert db.execute("SELECT COUNT(*) FROM media").fetchone()[0] % 5000 == 0
assert db.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
db.close()
"#;

fn sqlite(at: &Path) {
    let status = std::process::Command::new("python3").arg("-c").arg(SQLITE).arg(at).status().unwrap();
    assert!(status.success(), "SQLite on the mount");
}

#[test]
fn a_library_works_from_a_vault_on_a_network_share() {
    let Some(share) = share() else { return };
    let anchors = tempfile::tempdir().unwrap();
    // SAFETY: the only test of this binary, before any vault reads them.
    unsafe {
        std::env::set_var("CLEANROOM_VAULT_ANCHORS", anchors.path());
    }
    let root = share.join(format!("cleanroom-network-test-{}", std::process::id()));
    let local = tempfile::tempdir().unwrap();
    let at = local.path().join("mnt");
    let mut timings = Timings(Vec::new());

    let words = timings.time("create the vault", || Vault::create(&root, None).unwrap().1);
    let unlock = || Vault::unlock_with_words(&root, words.as_str()).unwrap();
    let mounted = timings.time("mount (lease included)", || mount(unlock(), &at).unwrap());

    // 40 photos of 2 MB, in folders by month, as the import files them.
    let photo: Vec<u8> = (0..2 << 20).map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    timings.time("write 40 photos of 2 MB (80 MB)", || {
        for i in 0..40 {
            let dir = at.join(format!("dedup/2026/{:02}", i % 12 + 1));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("photo-{i}.jpg")), &photo).unwrap();
        }
    });
    timings.time("read them back", || {
        for i in 0..40 {
            let read = fs::read(at.join(format!("dedup/2026/{:02}/photo-{i}.jpg", i % 12 + 1))).unwrap();
            assert!(read == photo, "photo {i}");
        }
    });
    fs::create_dir_all(at.join(".cleanroom")).unwrap();
    timings.time("SQLite: 5,000 rows in 20 transactions (WAL)", || sqlite(&at));

    // A 64 MB video, then 1 MB read from its middle.
    let video: Vec<u8> = (0..64u32 << 20).map(|i| (i >> 9) as u8).collect();
    timings.time("write a 64 MB video", || fs::write(at.join("video.mp4"), &video).unwrap());
    timings.time("read 1 MB from the middle of it", || {
        let mut file = fs::File::open(at.join("video.mp4")).unwrap();
        file.seek(SeekFrom::Start(40 << 20)).unwrap();
        let mut part = vec![0u8; 1 << 20];
        file.read_exact(&mut part).unwrap();
        assert!(part[..] == video[40 << 20..41 << 20]);
    });
    timings.time("rename a folder of 4 photos", || fs::rename(at.join("dedup/2026/01"), at.join("dedup/2026/13")).unwrap());

    // One machine at a time.
    let elsewhere = local.path().join("elsewhere");
    let refused = mount(unlock(), &elsewhere).err().expect("a second mount");
    assert!(refused.to_string().contains("this vault is open on"), "{refused}");

    timings.time("unmount (manifest saved)", || mounted.unmount().unwrap());
    let mounted = timings.time("mount again (manifest checked)", || mount(unlock(), &at).unwrap());
    timings.time("SQLite again on the same catalogue", || sqlite(&at));
    assert!(fs::read(at.join("dedup/2026/13/photo-0.jpg")).unwrap() == photo);
    mounted.unmount().unwrap();

    // The share serves an older catalogue: refused.
    let vault = unlock();
    let dir = vault.data().join(names::on_disk(&vault.encrypt_name(&read_diriv(&vault.data()).unwrap(), ".cleanroom")).0);
    let catalogue = dir.join(names::on_disk(&vault.encrypt_name(&read_diriv(&dir).unwrap(), "catalogue.sqlite")).0);
    drop(vault);
    let older = fs::read(&catalogue).unwrap();
    let mounted = mount(unlock(), &at).unwrap();
    sqlite(&at);
    mounted.unmount().unwrap();
    fs::write(&catalogue, &older).unwrap();
    let mounted = mount(unlock(), &at).unwrap();
    let error = fs::read(at.join(".cleanroom/catalogue.sqlite")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO), "{error}");
    mounted.unmount().unwrap();

    timings.print();
    fs::remove_dir_all(&root).unwrap();
}
