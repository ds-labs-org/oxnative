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
        authenticated_column_families: vec![],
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

// Written by the build before the store id, with key `[0x11; 32]`: the value
// "value" under `k` of the column family "secret", and the key check.
const OLD_VALUE: &str = "01001531db6f2a7344e8e031320bfcaddfed7e72a2fd170f067e0236c69d3f118c6f\
    543eed732a99dc958778352ba0";
const OLD_CHECK: &str = "01009be279487d81d11031b1b3cb935dcb1515e4abd903b4a852c542b571efa5df22\
    d7fd80fc3bd04bb698effbdf39fb9fb0ce00810e86198713580fdb25b2293c69";
const OLD_CFS: &[u8] = b"\x06secret";

fn hex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .filter_map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok())
        .collect()
}

/// A vault as the earlier build left it: no store id, sealed format 1.
fn old_vault(path: &Path) -> TestResult {
    fs::write(path.join("OXNATIVE"), UNBOUND_MARKER)?;
    raw(path, META_KEYSPACE, |meta| {
        meta.insert(b"vault_cfs", OLD_CFS)?;
        meta.insert(b"vault_check", hex(OLD_CHECK))
    })?;
    raw(path, "secret", |cf| cf.insert(b"k", hex(OLD_VALUE)))?;
    Ok(())
}

/// Databases created before the store id keep opening, and stay unbound.
#[test]
fn a_database_without_a_store_id_still_works() -> TestResult {
    let dir = TempDir::new()?;
    old_vault(dir.path())?;
    let db = open(dir.path())?;
    assert!(!db.is_bound_to_store());
    assert_eq!(db.store_id(), None);
    assert_eq!(get(&db, b"k")?, Some(b"value".to_vec()));
    put(&db, b"k2", b"v2")?;
    drop(db);
    assert_eq!(get(&open(dir.path())?, b"k2")?, Some(b"v2".to_vec()));
    assert_eq!(store_id(dir.path())?, None);

    let backup = TempDir::new()?;
    let backup = backup.path().join("backup");
    open(dir.path())?.backup(&backup)?;
    assert_eq!(fs::read_to_string(backup.join("OXNATIVE"))?, UNBOUND_MARKER);
    assert_eq!(get(&open(&backup)?, b"k")?, Some(b"value".to_vec()));
    Ok(())
}

/// A vault without data is new, whatever its marker says: an older build
/// stopped there, the marker was cut while being written, or it was planted.
#[test]
fn a_vault_without_data_is_always_created_bound() -> TestResult {
    for marker in [
        UNBOUND_MARKER,
        "oxnative 1\nengine fjall 3\nvault 1\n",
        "oxnative 2\nengine fjall 3\n",
        "oxnative 2\nengine fjall 3\nvaul",
    ] {
        let dir = TempDir::new()?;
        fs::write(dir.path().join("OXNATIVE"), marker)?;
        assert!(open(dir.path())?.is_bound_to_store(), "{marker:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join("OXNATIVE"))?,
            BOUND_MARKER,
            "{marker:?}"
        );
        assert!(open(dir.path())?.is_bound_to_store(), "{marker:?}");
    }
    Ok(())
}

/// Another process is writing the marker, or died doing so.
#[test]
fn a_marker_being_written_does_not_block_the_creation() -> TestResult {
    let dir = TempDir::new()?;
    fs::write(dir.path().join(".OXNATIVE.tmp-1-2-3"), "oxnative 2\n")?;
    assert!(open(dir.path())?.is_bound_to_store());
    assert_eq!(
        fs::read_to_string(dir.path().join("OXNATIVE"))?,
        BOUND_MARKER
    );
    Ok(())
}

#[test]
fn creating_leaves_only_the_complete_marker() -> TestResult {
    let dir = TempDir::new()?;
    drop(open(dir.path())?);
    let leftovers = fs::read_dir(dir.path())?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
        .count();
    assert_eq!(leftovers, 0);
    Ok(())
}

#[test]
fn the_store_id_can_be_recorded_elsewhere_and_compared() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(dir.path())?;
    let id = db.store_id().ok_or("no store id")?;
    drop(db);
    assert_eq!(store_id(dir.path())?, Some(id.to_vec()));
    assert_eq!(open(dir.path())?.store_id(), Some(id));
    Ok(())
}

#[test]
fn a_plain_database_is_never_bound() -> TestResult {
    let dir = TempDir::new()?;
    let plain = || Db::open_read_write(dir.path(), definitions(), DbOptions::default());
    drop(plain()?);
    raw(dir.path(), META_KEYSPACE, |m| {
        m.insert(b"store_id", [1; 16])
    })?;
    let db = plain()?;
    assert!(!db.is_bound_to_store());
    assert_eq!(db.store_id(), None);
    Ok(())
}
