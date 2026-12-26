//! A bulk load is added whole or not at all, whatever fails on the way, and
//! does not need more files open than the merge limit.

#![expect(clippy::panic_in_result_fn, reason = "assertions in tests")]

use super::*;
use std::error::Error;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

fn definitions() -> Vec<ColumnFamilyDefinition> {
    ["a", "b"]
        .into_iter()
        .map(|name| ColumnFamilyDefinition {
            name,
            use_iter: true,
            min_prefix_size: 0,
            unordered_writes: false,
        })
        .collect()
}

fn open(path: &Path) -> Result<Db, KvError> {
    Db::open_read_write(path, definitions(), DbOptions::default())
}

fn write_file(db: &Db, entries: &[(&str, &str)]) -> Result<PathBuf, KvError> {
    let mut file = db.new_sst_file()?;
    for (key, value) in entries {
        file.insert(key.as_bytes(), value.as_bytes())?;
    }
    file.finish()
}

/// One file for each of the two column families.
fn load_of(db: &Db) -> Result<Vec<(ColumnFamily, PathBuf)>, KvError> {
    Ok(vec![
        (db.column_family("a")?, write_file(db, &[("k", "a")])?),
        (db.column_family("b")?, write_file(db, &[("k", "b")])?),
    ])
}

fn loaded(db: &Db) -> Result<(bool, bool), KvError> {
    let snapshot = db.snapshot();
    Ok((
        snapshot.contains_key(&db.column_family("a")?, b"k")?,
        snapshot.contains_key(&db.column_family("b")?, b"k")?,
    ))
}

fn fail_at(db: &Db, step: BulkLoadStep, position: usize) -> TestResult {
    *db.inner.fail_bulk_load.lock().map_err(|_| "poisoned")? = Some((step, position));
    Ok(())
}

fn files_in_bulk(dir: &Path) -> Result<usize, io::Error> {
    Ok(fs::read_dir(dir.join(BULK_DIR))?.count())
}

/// What a bulk loader does when it is dropped, after success or failure.
fn delete(load: &[(ColumnFamily, PathBuf)]) -> Result<(), io::Error> {
    load.iter().try_for_each(|(_, path)| fs::remove_file(path))
}

#[test]
fn failure_while_preparing_loads_nothing() -> TestResult {
    let dir = TempDir::new()?;
    {
        let db = open(dir.path())?;
        let load = load_of(&db)?;
        fail_at(&db, BulkLoadStep::Prepare, 1)?;
        assert!(db.insert_stt_files(&load).is_err());
        assert_eq!((false, false), loaded(&db)?);
        assert!(db.inner.meta.get(BULK_LOAD_KEY)?.is_none());
        // Writes go on
        let mut transaction = db.start_transaction()?;
        transaction.insert(&db.column_family("a")?, b"other", b"v");
        transaction.commit()?;
        delete(&load)?;
    }
    assert_eq!(0, files_in_bulk(dir.path())?);
    assert_eq!((false, false), loaded(&open(dir.path())?)?);
    Ok(())
}

#[test]
fn failure_while_publishing_is_completed_by_the_next_open() -> TestResult {
    let dir = TempDir::new()?;
    {
        let db = open(dir.path())?;
        let load = load_of(&db)?;
        fail_at(&db, BulkLoadStep::Publish, 1)?;
        assert!(db.insert_stt_files(&load).is_err());
        // Nothing more is written on top of a load published in part
        let mut transaction = db.start_transaction()?;
        transaction.insert(&db.column_family("a")?, b"other", b"v");
        assert!(transaction.commit().is_err());
        assert!(db.insert_stt_files(&load).is_err());
        assert!(db.backup(&dir.path().with_extension("backup")).is_err());
        delete(&load)?;
    }
    let db = open(dir.path())?;
    assert_eq!((true, true), loaded(&db)?);
    assert!(db.inner.meta.get(BULK_LOAD_KEY)?.is_none());
    assert_eq!(0, files_in_bulk(dir.path())?);
    Ok(())
}

#[test]
fn an_interrupted_load_survives_moving_the_database() -> TestResult {
    let parent = TempDir::new()?;
    let (before, after) = (parent.path().join("before"), parent.path().join("after"));
    {
        let db = open(&before)?;
        let load = load_of(&db)?;
        fail_at(&db, BulkLoadStep::Publish, 1)?;
        assert!(db.insert_stt_files(&load).is_err());
        delete(&load)?;
    }
    fs::rename(&before, &after)?;
    assert_eq!((true, true), loaded(&open(&after)?)?);
    Ok(())
}

#[test]
fn a_read_only_handle_never_sees_part_of_an_interrupted_load() -> TestResult {
    let dir = TempDir::new()?;
    {
        let db = open(dir.path())?;
        let load = load_of(&db)?;
        fail_at(&db, BulkLoadStep::Publish, 1)?;
        assert!(db.insert_stt_files(&load).is_err());
        delete(&load)?;
    }
    let files = files_in_bulk(dir.path())?;
    let read_only = Db::open_read_only(dir.path(), definitions())?;
    assert_eq!((true, true), loaded(&read_only)?);
    drop(read_only);
    // The database itself is left as it was
    assert_eq!(files, files_in_bulk(dir.path())?);
    assert_eq!((true, true), loaded(&open(dir.path())?)?);
    Ok(())
}

#[test]
fn a_load_published_in_part_is_not_abandoned() -> TestResult {
    let dir = TempDir::new()?;
    {
        let db = open(dir.path())?;
        let load = load_of(&db)?;
        fail_at(&db, BulkLoadStep::Publish, 1)?;
        assert!(db.insert_stt_files(&load).is_err());
        delete(&load)?;
    }
    // Something else destroys the database's own files
    for entry in fs::read_dir(dir.path().join(BULK_DIR))? {
        fs::remove_file(entry?.path())?;
    }
    assert!(matches!(open(dir.path()), Err(KvError::Corruption(_))));
    Ok(())
}

#[test]
fn orphan_links_are_removed_on_open() -> TestResult {
    let dir = TempDir::new()?;
    drop(open(dir.path())?);
    for name in [format!("{PENDING_PREFIX}1.sst"), "merge-1.sst".to_owned()] {
        fs::write(dir.path().join(BULK_DIR).join(name), b"left by a crash")?;
    }
    drop(open(dir.path())?);
    assert_eq!(0, files_in_bulk(dir.path())?);
    Ok(())
}

/// More files than a merge opens at once, several of them holding each key.
#[test]
fn many_files_are_merged_in_order() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(dir.path())?;
    let a = db.column_family("a")?;
    let count = sst::MAX_OPEN_FILES * 3 + 1;
    let mut load = Vec::with_capacity(count);
    for i in 0..count {
        let shared = format!("shared-{}", i % 7);
        let own = format!("own-{i:05}");
        let value = i.to_string();
        load.push((
            a.clone(),
            write_file(&db, &[(&own, &value), (&shared, &value)])?,
        ));
    }
    db.insert_stt_files(&load)?;

    let snapshot = db.snapshot();
    assert_eq!(count + 7, snapshot.len(&a)?);
    for shared in 0..7 {
        // The last file holding the key wins
        let last = (0..count)
            .rev()
            .find(|i| i % 7 == shared)
            .ok_or("no file")?;
        assert_eq!(
            Some(last.to_string().as_bytes()),
            snapshot
                .get(&a, format!("shared-{shared}").as_bytes())?
                .as_deref()
        );
    }
    delete(&load)?;
    assert_eq!(
        0,
        files_in_bulk(dir.path())?,
        "intermediate files are removed"
    );
    Ok(())
}

#[cfg(feature = "vault")]
#[test]
fn many_sealed_files_are_merged() -> TestResult {
    let dir = TempDir::new()?;
    let db = Db::open_read_write_with_vault(
        dir.path(),
        definitions(),
        DbOptions::default(),
        VaultOptions {
            key: VaultKey::new([7; 32]),
            vault_column_families: vec!["a"],
            authenticated_column_families: vec![],
        },
    )?;
    let a = db.column_family("a")?;
    let count = sst::MAX_OPEN_FILES + 3;
    let mut load = Vec::with_capacity(count);
    for i in 0..count {
        let mut file = db.new_sst_file_for(&a)?;
        file.insert(format!("own-{i:05}").as_bytes(), i.to_string().as_bytes())?;
        file.insert(b"shared", i.to_string().as_bytes())?;
        load.push((a.clone(), file.finish()?));
    }
    db.insert_stt_files(&load)?;

    let snapshot = db.snapshot();
    assert_eq!(count + 1, snapshot.len(&a)?);
    assert_eq!(
        Some((count - 1).to_string().as_bytes()),
        snapshot.get(&a, b"shared")?.as_deref()
    );
    Ok(())
}
