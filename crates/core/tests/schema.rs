//! Versioned catalogue schema: new catalogues, catalogues written before versioning, and newer catalogues.

use cleanroom_core::schema::{self, SCHEMA_VERSION};
use cleanroom_core::sorter::PhotoSorter;
use cleanroom_testkit::*;
use rusqlite::Connection;

fn catalogue(env: &Env) -> Connection {
    Connection::open(env.library.join(".cleanroom/catalogue.sqlite")).unwrap()
}

#[test]
fn new_library_is_created_at_the_current_version() {
    let env = Env::new();
    drop(PhotoSorter::open(&env.library).unwrap());
    assert_eq!(schema::version(&catalogue(&env)).unwrap(), SCHEMA_VERSION);
}

#[test]
fn catalogue_from_before_versioning_is_upgraded_without_losing_data() {
    let env = Env::new();
    save(&scene(7), &env.source.join("photo.jpg"));
    let first = run(&env.library, &env.source);
    assert_eq!(first["unique"], 1, "{first:#}");
    {
        // What a catalogue looked like before these columns and before versioning.
        let db = catalogue(&env);
        db.execute_batch("ALTER TABLE known DROP COLUMN master;
                          ALTER TABLE imports DROP COLUMN reason;
                          PRAGMA user_version = 0;").unwrap();
    }

    drop(PhotoSorter::open(&env.library).unwrap());

    let db = catalogue(&env);
    assert_eq!(schema::version(&db).unwrap(), SCHEMA_VERSION);
    let (known, master): (i64, i64) =
        db.query_row("SELECT COUNT(*), SUM(master) FROM known", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((known, master), (1, 1), "existing rows are kept, new column filled with its default");
    let reasons: i64 = db.query_row("SELECT COUNT(reason) FROM imports", [], |r| r.get(0)).unwrap();
    assert_eq!(reasons, 0, "the restored column exists and is empty");
}

#[test]
fn upgrading_twice_changes_nothing() {
    let env = Env::new();
    drop(PhotoSorter::open(&env.library).unwrap());
    let db = catalogue(&env);
    let before: String = db.query_row("SELECT group_concat(sql, ';') FROM sqlite_master", [], |r| r.get(0)).unwrap();
    schema::upgrade(&db).unwrap();
    let after: String = db.query_row("SELECT group_concat(sql, ';') FROM sqlite_master", [], |r| r.get(0)).unwrap();
    assert_eq!(before, after);
}

#[test]
fn catalogue_from_a_newer_version_is_refused() {
    let env = Env::new();
    drop(PhotoSorter::open(&env.library).unwrap());
    catalogue(&env).pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
    let error = PhotoSorter::open(&env.library).err().expect("a newer catalogue must not be opened");
    assert!(error.to_string().contains("newer version of Cleanroom"), "{error:#}");
    assert_eq!(schema::version(&catalogue(&env)).unwrap(), SCHEMA_VERSION + 1, "left untouched");
}
