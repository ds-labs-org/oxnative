//! Sealed values are bound to the database they were written in (#38).

#![expect(clippy::panic_in_result_fn, reason = "assertions in tests")]

use super::*;
use crate::{ColumnFamilyDefinition, Db, DbOptions, META_KEYSPACE};
use fjall::KeyspaceCreateOptions;
use std::error::Error;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const KEY: [u8; 32] = [0x11; 32];
const BOUND_MARKER: &str = "oxnative 2\nengine fjall 3\nvault 2\n";
const UNBOUND_MARKER: &str = "oxnative 2\nengine fjall 3\nvault 1\n";

fn definitions() -> Vec<ColumnFamilyDefinition> {
    vec![ColumnFamilyDefinition {
        name: "secret",
        use_iter: true,
        min_prefix_size: 0,
        unordered_writes: false,
    }]
}

fn options() -> VaultOptions {
    VaultOptions {
        key: VaultKey::new(KEY),
        vault_column_families: vec!["secret"],
    }
}

fn open(path: &Path) -> Result<Db, KvError> {
    Db::open_read_write_with_vault(path, definitions(), DbOptions::default(), options())
}

fn put(db: &Db, key: &[u8], value: &[u8]) -> TestResult {
    let secret = db.column_family("secret")?;
    let mut t = db.start_transaction()?;
    t.insert(&secret, key, value);
    t.commit()?;
    db.flush()?;
    Ok(())
}

fn get(db: &Db, key: &[u8]) -> Result<Option<Vec<u8>>, KvError> {
    let secret = db.column_family("secret")?;
    Ok(db.get(&secret, key)?.map(Vec::from))
}

/// Reads and writes the stored bytes of a database that is closed, as someone
/// with access to its files can.
fn raw<T>(
    path: &Path,
    keyspace: &str,
    f: impl FnOnce(&fjall::Keyspace) -> Result<T, fjall::Error>,
) -> Result<T, Box<dyn Error>> {
    let db = fjall::Database::builder(path.join("fjall")).open()?;
    let keyspace = db.keyspace(keyspace, KeyspaceCreateOptions::default)?;
    let result = f(&keyspace)?;
    db.persist(fjall::PersistMode::SyncAll)?;
    Ok(result)
}

fn store_id(path: &Path) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    raw(path, META_KEYSPACE, |meta| {
        Ok(meta.get(b"store_id")?.map(|v| v.to_vec()))
    })
}

#[test]
fn a_new_vault_gets_its_own_store_id() -> TestResult {
    let (a, b) = (TempDir::new()?, TempDir::new()?);
    for dir in [&a, &b] {
        drop(open(dir.path())?);
        assert_eq!(
            fs::read_to_string(dir.path().join("OXNATIVE"))?,
            BOUND_MARKER
        );
    }
    let (a, b) = (store_id(a.path())?, store_id(b.path())?);
    assert_eq!(a.as_ref().map(Vec::len), Some(16));
    assert_ne!(a, b);
    Ok(())
}

#[test]
fn a_value_moved_from_another_database_does_not_open() -> TestResult {
    let (a, b) = (TempDir::new()?, TempDir::new()?);
    put(&open(a.path())?, b"k", b"from a")?;
    put(&open(b.path())?, b"k", b"from b")?;
    let stored = raw(a.path(), "secret", |cf| cf.get(b"k"))?.ok_or("no value")?;
    raw(b.path(), "secret", |cf| cf.insert(b"k", stored))?;
    assert!(matches!(
        get(&open(b.path())?, b"k"),
        Err(KvError::Corruption(_))
    ));
    Ok(())
}

#[test]
fn a_bulk_file_of_another_database_is_refused() -> TestResult {
    let (a, b) = (TempDir::new()?, TempDir::new()?);
    let (a, b) = (open(a.path())?, open(b.path())?);
    let mut file = a.new_sst_file_for(&a.column_family("secret")?)?;
    file.insert(b"k", b"from a")?;
    let path = file.finish()?;
    let result = b.insert_stt_files(&[(b.column_family("secret")?, path)]);
    assert!(matches!(result, Err(KvError::Corruption(_))));
    assert_eq!(get(&b, b"k")?, None);
    Ok(())
}

#[test]
fn changing_or_removing_the_store_id_fails_the_open() -> TestResult {
    let dir = TempDir::new()?;
    put(&open(dir.path())?, b"k", b"v")?;
    let id = store_id(dir.path())?.ok_or("no store id")?;

    raw(dir.path(), META_KEYSPACE, |m| {
        m.insert(b"store_id", [0; 16])
    })?;
    assert!(open(dir.path()).is_err(), "changed");

    raw(dir.path(), META_KEYSPACE, |m| m.remove(b"store_id"))?;
    assert!(open(dir.path()).is_err(), "removed");
    fs::write(dir.path().join("OXNATIVE"), UNBOUND_MARKER)?;
    assert!(open(dir.path()).is_err(), "removed, with the older marker");

    fs::write(dir.path().join("OXNATIVE"), BOUND_MARKER)?;
    raw(dir.path(), META_KEYSPACE, |m| {
        m.insert(b"store_id", id.as_slice())
    })?;
    assert_eq!(get(&open(dir.path())?, b"k")?, Some(b"v".to_vec()));
    Ok(())
}

#[test]
fn a_backup_keeps_the_store_id() -> TestResult {
    let dir = TempDir::new()?;
    let backup = dir.path().join("backup");
    let source = dir.path().join("source");
    let db = open(&source)?;
    assert!(db.is_bound_to_store());
    put(&db, b"k", b"v")?;
    db.backup(&backup)?;
    drop(db);
    assert_eq!(get(&open(&backup)?, b"k")?, Some(b"v".to_vec()));
    assert_eq!(fs::read_to_string(backup.join("OXNATIVE"))?, BOUND_MARKER);
    assert_eq!(store_id(&backup)?, store_id(&source)?);
    Ok(())
}

/// Databases created before the store id keep opening, and stay unbound.
#[test]
fn a_database_without_a_store_id_still_works() -> TestResult {
    let dir = TempDir::new()?;
    // A creation that an older build stopped after writing the marker
    fs::create_dir_all(dir.path())?;
    fs::write(dir.path().join("OXNATIVE"), UNBOUND_MARKER)?;
    put(&open(dir.path())?, b"k", b"v")?;
    assert!(!open(dir.path())?.is_bound_to_store());
    assert_eq!(get(&open(dir.path())?, b"k")?, Some(b"v".to_vec()));
    assert_eq!(store_id(dir.path())?, None);

    let backup = TempDir::new()?;
    let backup = backup.path().join("backup");
    open(dir.path())?.backup(&backup)?;
    assert_eq!(fs::read_to_string(backup.join("OXNATIVE"))?, UNBOUND_MARKER);
    assert_eq!(get(&open(&backup)?, b"k")?, Some(b"v".to_vec()));
    Ok(())
}
