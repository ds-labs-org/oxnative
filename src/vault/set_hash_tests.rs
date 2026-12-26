//! The set of keys of authenticated column families is verifiable (#38).

#![expect(clippy::panic_in_result_fn, reason = "assertions in tests")]

use super::*;
use crate::{ColumnFamilyDefinition, Db, DbOptions, META_KEYSPACE};
use fjall::KeyspaceCreateOptions;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use xxhash_rust::xxh3::xxh3_128;

type TestResult = Result<(), Box<dyn Error>>;

const KEY: [u8; 32] = [0x11; 32];

fn definitions() -> Vec<ColumnFamilyDefinition> {
    ["index", "other", "plain", "secret"]
        .into_iter()
        .map(|name| ColumnFamilyDefinition {
            name,
            use_iter: true,
            min_prefix_size: 0,
            unordered_writes: false,
        })
        .collect()
}

fn options(authenticated: &[&'static str]) -> VaultOptions {
    VaultOptions {
        key: VaultKey::new(KEY),
        vault_column_families: vec!["secret"],
        authenticated_column_families: authenticated.to_vec(),
    }
}

fn open_with(path: &Path, authenticated: &[&'static str]) -> Result<Db, KvError> {
    let options = options(authenticated);
    Db::open_read_write_with_vault(path, definitions(), DbOptions::default(), options)
}

fn open(path: &Path) -> Result<Db, KvError> {
    open_with(path, &["index", "other"])
}

fn insert(db: &Db, cf: &str, keys: &[&[u8]]) -> TestResult {
    let cf = db.column_family(name(cf))?;
    let mut t = db.start_transaction()?;
    for key in keys {
        t.insert_empty(&cf, key);
    }
    t.commit()?;
    Ok(())
}

fn name(cf: &str) -> &'static str {
    ["index", "other", "plain", "secret"]
        .into_iter()
        .find(|n| *n == cf)
        .unwrap_or("default")
}

fn remove(db: &Db, cf: &str, keys: &[&[u8]]) -> TestResult {
    let cf = db.column_family(name(cf))?;
    let mut t = db.start_transaction()?;
    for key in keys {
        t.remove(&cf, key);
    }
    t.commit()?;
    Ok(())
}

fn verify(db: &Db, cf: &str) -> Result<(), KvError> {
    db.snapshot().verify(&db.column_family(name(cf))?)
}

/// Both authenticated column families are as their set hash says.
fn assert_intact(db: &Db) -> TestResult {
    verify(db, "index")?;
    verify(db, "other")?;
    Ok(())
}

/// Reads and writes a database that is closed, as someone with access to its
/// files can.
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

fn populated(dir: &Path) -> TestResult {
    let db = open(dir)?;
    insert(&db, "index", &[b"a", b"b", b"c"])?;
    insert(&db, "other", &[b"d"])?;
    Ok(())
}

fn is_corruption(result: &Result<(), KvError>) -> bool {
    matches!(result, Err(KvError::Corruption(_)))
}

// --- Writes keep the set hash up to date ---

#[test]
fn every_way_of_writing_keeps_the_set_verifiable() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(dir.path())?;
    assert_intact(&db)?;
    let index = db.column_family("index")?;

    insert(&db, "index", &[b"a", b"b", b"c"])?;
    assert_intact(&db)?;
    // Inserting again and removing what is absent change nothing
    insert(&db, "index", &[b"a"])?;
    remove(&db, "index", &[b"absent", b"b"])?;
    assert_intact(&db)?;

    let mut t = db.start_readable_transaction()?;
    t.insert_empty(&index, b"d");
    t.remove(&index, b"a");
    t.insert_empty(&index, b"e");
    t.remove(&index, b"e");
    t.commit()?;
    assert_intact(&db)?;

    let mut t = db.start_transaction()?;
    t.insert_empty(&index, b"f");
    t.remove_range(&index, b"a", b"z");
    t.insert_empty(&index, b"c");
    t.insert_empty(&index, b"g");
    t.commit()?;
    assert_intact(&db)?;

    db.insert(&index, b"h", b"")?;
    db.insert(&index, b"h", b"")?;
    assert_intact(&db)?;
    let snapshot = db.snapshot();
    insert(&db, "index", &[b"i"])?;
    snapshot.verify(&index)?;
    assert_intact(&db)?;
    drop((snapshot, index, db));

    assert_intact(&open(dir.path())?)?;
    let read_only =
        Db::open_read_only_with_vault(dir.path(), definitions(), options(&["other", "index"]))?;
    assert_intact(&read_only)
}

#[test]
fn random_writes_and_range_removals_keep_the_set_verifiable() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    let mut expected = BTreeSet::new();
    let mut state = 0x9E37_79B9_u32;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state.to_le_bytes()
    };
    for _ in 0..200 {
        let mut t = db.start_transaction()?;
        for _ in 0..8 {
            let [op, a, b, _] = next();
            let (a, b) = ([a % 32], [b % 32]);
            match op % 8 {
                0 => {
                    t.remove_range(&index, &a, &b);
                    expected.retain(|k| !(a[0] <= *k && *k < b[0]));
                }
                1..=3 => {
                    t.remove(&index, &a);
                    expected.remove(&a[0]);
                }
                _ => {
                    t.insert_empty(&index, &a);
                    expected.insert(a[0]);
                }
            }
        }
        t.commit()?;
        verify(&db, "index")?;
    }
    assert_eq!(db.snapshot().len(&index)?, expected.len());
    Ok(())
}

#[test]
fn concurrent_commits_do_not_lose_updates() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(dir.path())?;
    let results: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4_u8)
            .map(|thread| {
                let writer = &db;
                scope.spawn(move || -> Result<(), KvError> {
                    let index = writer.column_family("index")?;
                    for i in 0..100_u8 {
                        let mut t = writer.start_transaction()?;
                        // Overlapping keys between threads
                        t.insert_empty(&index, &[i % 16]);
                        t.remove(&index, &[(i + thread) % 16]);
                        t.insert_empty(&index, &[thread, i]);
                        t.commit()?;
                    }
                    Ok(())
                })
            })
            .collect();
        threads
            .into_iter()
            .map(std::thread::ScopedJoinHandle::join)
            .collect()
    });
    for result in results {
        result.map_err(|_| "a writer panicked")??;
    }
    assert_intact(&db)
}

// --- Changes made to the files are detected ---

#[test]
fn a_removed_key_is_detected_and_stays_detected() -> TestResult {
    let dir = TempDir::new()?;
    populated(dir.path())?;
    raw(dir.path(), "index", |cf| cf.remove(b"b"))?;
    let db = open(dir.path())?;
    assert!(is_corruption(&verify(&db, "index")));
    verify(&db, "other")?;
    // Later writes must not absorb the difference
    insert(&db, "index", &[b"z"])?;
    assert!(is_corruption(&verify(&db, "index")));
    Ok(())
}

#[test]
fn an_added_or_restored_key_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    populated(dir.path())?;
    raw(dir.path(), "index", |cf| cf.insert(b"added", b""))?;
    assert!(is_corruption(&verify(&open(dir.path())?, "index")));
    raw(dir.path(), "index", |cf| cf.remove(b"added"))?;

    remove(&open(dir.path())?, "index", &[b"a"])?;
    assert_intact(&open(dir.path())?)?;
    raw(dir.path(), "index", |cf| cf.insert(b"a", b""))?;
    assert!(is_corruption(&verify(&open(dir.path())?, "index")));
    Ok(())
}

#[test]
fn a_key_moved_between_column_families_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    populated(dir.path())?;
    raw(dir.path(), "index", |cf| cf.remove(b"a"))?;
    raw(dir.path(), "other", |cf| cf.insert(b"a", b""))?;
    let db = open(dir.path())?;
    assert!(is_corruption(&verify(&db, "index")));
    assert!(is_corruption(&verify(&db, "other")));
    Ok(())
}

#[test]
fn an_older_set_hash_is_detected_and_a_missing_one_is_an_error() -> TestResult {
    let dir = TempDir::new()?;
    populated(dir.path())?;
    let older = raw(dir.path(), META_KEYSPACE, |m| m.get(b"set_hash"))?.ok_or("no record")?;
    insert(&open(dir.path())?, "index", &[b"later"])?;

    raw(dir.path(), META_KEYSPACE, |m| m.insert(b"set_hash", older))?;
    assert!(is_corruption(&verify(&open(dir.path())?, "index")));

    raw(dir.path(), META_KEYSPACE, |m| m.remove(b"set_hash"))?;
    let db = open(dir.path())?;
    assert!(is_corruption(&verify(&db, "index")));
    assert!(insert(&db, "index", &[b"more"]).is_err(), "no fresh start");
    Ok(())
}

#[test]
fn the_authenticated_set_cannot_be_dropped_or_changed() -> TestResult {
    let dir = TempDir::new()?;
    populated(dir.path())?;
    for other in [&[][..], &["index"], &["index", "other", "plain"]] {
        assert!(open_with(dir.path(), other).is_err(), "{other:?}");
    }
    // Forgetting that the database has set hashes does not help
    raw(dir.path(), META_KEYSPACE, |m| {
        m.remove(b"vault_auth_cfs")?;
        m.remove(b"set_hash")
    })?;
    assert!(open_with(dir.path(), &[]).is_err());
    Ok(())
}

#[test]
fn a_column_family_cannot_be_authenticated_later() -> TestResult {
    let dir = TempDir::new()?;
    drop(open_with(dir.path(), &[])?);
    assert!(open(dir.path()).is_err());
    drop(open_with(dir.path(), &[])?);
    Ok(())
}

#[test]
fn only_known_and_authenticated_column_families_are_accepted() -> TestResult {
    let dir = TempDir::new()?;
    assert!(open_with(dir.path(), &["unknown"]).is_err());
    assert!(!dir.path().join("OXNATIVE").exists(), "no side effects");
    let db = open(dir.path())?;
    assert!(verify(&db, "plain").is_err());
    Ok(())
}

#[test]
fn a_vault_without_a_store_id_cannot_be_authenticated() -> TestResult {
    let dir = TempDir::new()?;
    drop(open_with(dir.path(), &[])?);
    // As an older build would have left it
    fs::write(
        dir.path().join("OXNATIVE"),
        "oxnative 2\nengine fjall 3\nvault 1\n",
    )?;
    raw(dir.path(), META_KEYSPACE, |m| m.remove(b"store_id"))?;
    assert!(open(dir.path()).is_err());
    Ok(())
}

// Block types, and the layout of a block header: magic (4), type (1), data
// checksum (16), two lengths (4 each), header checksum (4)
const DATA_BLOCK: u8 = 0;
const INDEX_BLOCK: u8 = 1;
const FILTER_BLOCK: u8 = 2;
const HEADER: usize = 33;

/// Rewrites every block of one type in a table file and fixes its checksums,
/// which are not keyed.
fn patch_blocks(
    path: &Path,
    block_type: u8,
    edit: impl Fn(&mut [u8]),
) -> Result<usize, Box<dyn Error>> {
    let mut patched = 0;
    let mut file = fs::read(path)?;
    for start in 0..file.len().saturating_sub(HEADER) {
        let Some((header, rest)) = file
            .get_mut(start..)
            .and_then(|tail| tail.split_at_mut_checked(HEADER))
        else {
            continue;
        };
        let (checked, checksum) = header.split_at_mut(29);
        if !checked.starts_with(b"LSM\x03")
            || checked.get(4) != Some(&block_type)
            || checksum != header_checksum(checked).as_slice()
        {
            continue;
        }
        let length = u32::from_le_bytes(checked[21..25].try_into()?);
        let Some(data) = rest.get_mut(..usize::try_from(length)?) else {
            continue;
        };
        edit(data);
        checked[5..21].copy_from_slice(&xxh3_128(data).to_le_bytes());
        checksum.copy_from_slice(&header_checksum(checked));
        patched += 1;
    }
    fs::write(path, file)?;
    Ok(patched)
}

/// Clears the bits of a bloom filter, which follow magic (4), type, hash, m (8)
/// and k (8): lookups then say no key is there, scans still return them.
fn empty_filter(data: &mut [u8]) {
    if let Some(bits) = data.get_mut(22..) {
        bits.fill(0);
    }
}

/// Empties the filters of all the tables.
fn empty_filters(path: &Path) -> Result<usize, Box<dyn Error>> {
    let mut patched = 0;
    for table in table_files(path)? {
        patched += patch_blocks(&table, FILTER_BLOCK, empty_filter)?;
    }
    Ok(patched)
}

fn header_checksum(header: &[u8]) -> [u8; 4] {
    let mut checksum = [0; 4];
    checksum.copy_from_slice(&xxh3_128(header).to_le_bytes()[..4]);
    checksum
}

#[test]
fn a_key_hidden_from_lookups_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    populated(dir.path())?;
    raw(
        dir.path(),
        "index",
        fjall::Keyspace::rotate_memtable_and_wait,
    )?;
    assert!(empty_filters(&dir.path().join("fjall"))? > 0);
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    assert!(
        !db.contains_key(&index, b"a")?,
        "the tampering has an effect"
    );
    assert_eq!(db.snapshot().len(&index)?, 3, "a scan still sees the key");
    assert!(is_corruption(&verify(&db, "index")));
    Ok(())
}

// --- A range or prefix read that disagrees with a full iteration ---

fn table_files(path: &Path) -> Result<BTreeSet<PathBuf>, Box<dyn Error>> {
    let mut found = BTreeSet::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if path.parent().is_some_and(|dir| dir.ends_with("tables")) {
            found.insert(path);
        }
    }
    Ok(found)
}

fn scanned(mut iter: crate::Iter<'_>) -> Result<Vec<Vec<u8>>, KvError> {
    let mut keys = Vec::new();
    while let Some(key) = iter.key() {
        keys.push(key.to_vec());
        iter.next();
    }
    iter.status()?;
    Ok(keys)
}

/// Adds a table of deletion markers stored out of order, with an empty filter:
/// a full iteration and lookups still return `k2`, a prefix scan does not.
fn hide_from_prefix_scans(path: &Path) -> TestResult {
    populated(path)?;
    insert(&open(path)?, "index", &[b"k1", b"k2", b"k3"])?;
    raw(path, "index", fjall::Keyspace::rotate_memtable_and_wait)?;
    let fjall_dir = path.join("fjall");
    let before = table_files(&fjall_dir)?;
    // One restart interval of markers for absent keys, then "k2" in the next
    raw(path, "index", |cf| {
        cf.remove("d99")?;
        for i in 0..16 {
            cf.remove(format!("e{i:02}"))?;
        }
        cf.remove("k2")?;
        cf.rotate_memtable_and_wait()
    })?;
    let after = table_files(&fjall_dir)?;
    let added = after.difference(&before).collect::<Vec<_>>();
    let [table] = added.as_slice() else {
        return Err(format!("expected one new table, got {added:?}").into());
    };
    // The first key now sorts after all the others
    let renamed = patch_blocks(table, DATA_BLOCK, |data| {
        if let Some(at) = data.windows(3).position(|w| w == b"d99")
            && let Some(byte) = data.get_mut(at)
        {
            *byte = b'z';
        }
    })?;
    let emptied = patch_blocks(table, FILTER_BLOCK, empty_filter)?;
    assert!(renamed > 0 && emptied > 0);
    Ok(())
}

#[test]
fn a_key_hidden_from_prefix_scans_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    hide_from_prefix_scans(dir.path())?;
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    let reader = db.snapshot();
    assert!(reader.contains_key(&index, b"k2")?);
    assert!(scanned(reader.iter(&index))?.contains(&b"k2".to_vec()));
    assert_eq!(
        scanned(reader.scan_prefix(&index, b"k"))?,
        [b"k1".to_vec(), b"k3".to_vec()],
        "the tampering has an effect"
    );
    assert!(is_corruption(&reader.verify(&index)));
    Ok(())
}

/// A key long enough that a table of a few hundred has a two-level index.
fn long_key(i: u32) -> Vec<u8> {
    let mut key = format!("{i:04}~").into_bytes();
    key.resize(200, b'.');
    key
}

/// Raises one separator of the top level index of a table into the gap before
/// the next key, and returns that key: the data and the filters are untouched.
/// With `both_levels`, the separator below it is raised too, a little less.
fn hide_behind_the_index(path: &Path, both_levels: bool) -> Result<u32, Box<dyn Error>> {
    let db = open(path)?;
    let keys = (0..400).map(long_key).collect::<Vec<_>>();
    let keys = keys.iter().map(Vec::as_slice).collect::<Vec<_>>();
    insert(&db, "index", &keys)?;
    drop(db);
    raw(path, "index", fjall::Keyspace::rotate_memtable_and_wait)?;
    let tables = table_files(&path.join("fjall").join("keyspaces"))?;
    for table in &tables {
        for i in 1..399 {
            // The separator ending a part of the index is in that part and
            // in the top level, which is written after the parts
            let separator = long_key(i);
            let found = Cell::new(0);
            let original = fs::read(table)?;
            patch_blocks(table, INDEX_BLOCK, |data| {
                if let Some(at) = data.windows(separator.len()).position(|w| w == separator) {
                    found.set(found.get() + 1);
                    if found.get() == 2
                        && let Some(raised) = data.get_mut(at..at + 5)
                    {
                        raised.copy_from_slice(format!("{:04}!", i + 1).as_bytes());
                    }
                }
            })?;
            if found.get() == 2 {
                if both_levels {
                    found.set(0);
                    patch_blocks(table, INDEX_BLOCK, |data| {
                        if let Some(at) = data.windows(separator.len()).position(|w| w == separator)
                        {
                            found.set(found.get() + 1);
                            if found.get() == 1
                                && let Some(raised) = data.get_mut(at..at + 6)
                            {
                                // Above the key it was, below the next one
                                raised.copy_from_slice(format!("{i:04}~~").as_bytes());
                            }
                        }
                    })?;
                }
                return Ok(i + 1);
            }
            fs::write(table, original)?;
        }
    }
    Err(format!("no two-level index in {tables:?}").into())
}

fn assert_raised_separator_detected(both_levels: bool) -> TestResult {
    let dir = TempDir::new()?;
    let hidden = hide_behind_the_index(dir.path(), both_levels)?;
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    let reader = db.snapshot();
    let key = long_key(hidden);
    assert!(reader.contains_key(&index, &key)?);
    assert!(scanned(reader.iter(&index))?.contains(&key));
    assert!(
        scanned(reader.scan_prefix(&index, format!("{hidden:04}").as_bytes()))?.is_empty(),
        "the tampering has an effect"
    );
    assert!(is_corruption(&reader.verify(&index)));
    Ok(())
}

#[test]
fn a_raised_index_separator_is_detected() -> TestResult {
    assert_raised_separator_detected(false)
}

#[test]
fn raised_separators_on_both_index_levels_are_detected() -> TestResult {
    assert_raised_separator_detected(true)
}

/// The check of the tables must not reject what the database writes itself.
#[test]
fn large_overwritten_and_compacted_tables_pass_verification() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    for round in 0..5_u32 {
        let mut t = db.start_transaction()?;
        for i in 0..600 {
            t.insert_empty(&index, &long_key(i * (round + 1)));
        }
        for i in (0..600).step_by(7) {
            t.remove(&index, &long_key(i * (round + 2)));
        }
        t.commit()?;
        index.keyspace.rotate_memtable_and_wait()?;
        assert_intact(&db)?;
    }
    db.compact(&index)?;
    assert_intact(&db)?;
    Ok(())
}

// --- Not yet covered by the set hash: refused ---

#[test]
fn bulk_loads_and_backups_of_authenticated_data_are_refused_for_now() -> TestResult {
    let dir = TempDir::new()?;
    let db = open(&dir.path().join("db"))?;
    let index = db.column_family("index")?;
    let mut file = db.new_sst_file_for(&index)?;
    file.insert(b"a", b"")?;
    let path = file.finish()?;
    assert!(db.insert_stt_files(&[(index, path)]).is_err());
    assert!(db.backup(&dir.path().join("backup")).is_err());
    assert!(!dir.path().join("backup").exists());
    assert_intact(&db)?;

    let plain = db.column_family("plain")?;
    let mut file = db.new_sst_file_for(&plain)?;
    file.insert(b"a", b"")?;
    let path = file.finish()?;
    db.insert_stt_files(&[(plain, path)])?;
    Ok(())
}

// --- Known gaps found by the audit of #44: these tests fail until fixed ---

/// `k1` and `k2` in one table, the removal of `k2` (with the addition of `k0`
/// if asked) in a newer one, which is returned.
fn removed_in_newer_table(path: &Path, add_k0: bool) -> Result<PathBuf, Box<dyn Error>> {
    insert(&open(path)?, "index", &[b"k1", b"k2"])?;
    raw(path, "index", fjall::Keyspace::rotate_memtable_and_wait)?;
    let before = table_files(&path.join("fjall"))?;
    {
        let db = open(path)?;
        let index = db.column_family("index")?;
        let mut t = db.start_transaction()?;
        t.remove(&index, b"k2");
        if add_k0 {
            t.insert_empty(&index, b"k0");
        }
        t.commit()?;
    }
    raw(path, "index", fjall::Keyspace::rotate_memtable_and_wait)?;
    let after = table_files(&path.join("fjall"))?;
    Ok(after.difference(&before).next().ok_or("no table")?.clone())
}

/// A removed key that lookups find again while a full iteration does not.
fn assert_resurrection_detected(path: &Path) -> TestResult {
    let db = open(path)?;
    let index = db.column_family("index")?;
    let reader = db.snapshot();
    assert!(!scanned(reader.iter(&index))?.contains(&b"k2".to_vec()));
    assert!(
        reader.contains_key(&index, b"k2")?,
        "the tampering has an effect"
    );
    assert!(is_corruption(&reader.verify(&index)));
    Ok(())
}

#[test]
#[ignore = "fails: verify() does not look up removed keys"]
fn a_removed_key_brought_back_by_a_tombstone_filter_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    let newer = removed_in_newer_table(dir.path(), false)?;
    assert!(patch_blocks(&newer, FILTER_BLOCK, empty_filter)? > 0);
    assert_resurrection_detected(dir.path())
}

#[test]
#[ignore = "fails: verify() does not check the order of the levels"]
fn a_removed_key_brought_back_by_reordering_levels_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    let newer = removed_in_newer_table(dir.path(), true)?;
    let keyspace = newer
        .parent()
        .and_then(Path::parent)
        .ok_or("no directory")?;
    let current = fs::read(keyspace.join("current"))?;
    let version = u64::from_le_bytes(current.get(..8).ok_or("short file")?.try_into()?);
    let manifest = keyspace.join(format!("v{version}"));
    let mut file = fs::read(&manifest)?;
    // Seven levels: L0 has one run of one table, L1 to L5 are empty, L6 holds
    // the older table. Swaps the two 33-byte table entries.
    let at = file
        .windows(6)
        .position(|w| w == [7, 1, 1, 0, 0, 0])
        .ok_or("unexpected manifest")?;
    let (head, tail) = file.split_at_mut_checked(at + 49).ok_or("short manifest")?;
    head.get_mut(at + 6..at + 39)
        .ok_or("short manifest")?
        .swap_with_slice(tail.get_mut(..33).ok_or("short manifest")?);
    fs::write(&manifest, file)?;
    assert_resurrection_detected(dir.path())
}

/// Recreates the column family `index` without compression, so that a test can
/// edit its blocks in place. Someone tampering would compress them again.
fn without_compression(path: &Path) -> TestResult {
    drop(open(path)?);
    let db = fjall::Database::builder(path.join("fjall")).open()?;
    let index = db.keyspace("index", KeyspaceCreateOptions::default)?;
    db.delete_keyspace(index)?;
    db.keyspace("index", || {
        KeyspaceCreateOptions::default()
            .data_block_compression_policy(fjall::config::CompressionPolicy::disabled())
    })?;
    db.persist(fjall::PersistMode::SyncAll)?;
    Ok(())
}

/// One table with one block of `count` keys `k00`, `k01`... with 100-byte values.
fn table_with_values(path: &Path, count: u32) -> Result<PathBuf, Box<dyn Error>> {
    without_compression(path)?;
    {
        let db = open(path)?;
        let index = db.column_family("index")?;
        let mut t = db.start_transaction()?;
        for i in 0..count {
            t.insert(&index, format!("k{i:02}").as_bytes(), &[7; 100]);
        }
        t.commit()?;
    }
    let before = table_files(&path.join("fjall"))?;
    raw(path, "index", fjall::Keyspace::rotate_memtable_and_wait)?;
    let after = table_files(&path.join("fjall"))?;
    Ok(after.difference(&before).next().ok_or("no table")?.clone())
}

fn varint(data: &[u8], at: &mut usize) -> usize {
    let (mut value, mut shift) = (0, 0);
    while let Some(&byte) = data.get(*at) {
        *at += 1;
        value |= usize::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            break;
        }
        shift += 7;
    }
    value
}

/// Offset and length of each value of a data block.
fn value_spans(data: &[u8]) -> Vec<(usize, usize)> {
    let Some(&interval) = data.len().checked_sub(31).and_then(|at| data.get(at)) else {
        return Vec::new();
    };
    let (mut at, mut spans) = (0, Vec::new());
    while let Some(&kind) = data.get(at) {
        if kind == 255 || interval == 0 {
            break;
        }
        at += 1;
        varint(data, &mut at);
        if spans.len() % usize::from(interval) != 0 {
            varint(data, &mut at);
        }
        let key_length = varint(data, &mut at);
        at += key_length;
        let length = if kind == 0 { varint(data, &mut at) } else { 0 };
        spans.push((at, length));
        at += length;
    }
    spans
}

/// Entries that look like a restart head followed by others, then the end.
fn shadow(head: &str, rest: &[String]) -> Vec<u8> {
    let length = |key: &str| u8::try_from(key.len()).unwrap_or(u8::MAX);
    let mut out = vec![0, 0, length(head)];
    out.extend_from_slice(head.as_bytes());
    out.push(0);
    for key in rest {
        out.extend_from_slice(&[0, 0, 0, length(key)]);
        out.extend_from_slice(key.as_bytes());
        out.push(0);
    }
    out.push(255);
    out
}

/// Writes `entries` inside the value of entry `entry`, which a scan of the whole
/// block skips, and points the restart `restart` of the binary index at them.
fn plant(data: &mut [u8], entry: usize, restart: usize, entries: &[u8]) {
    let Some(&(at, length)) = value_spans(data).get(entry) else {
        return;
    };
    let trailer = data.len() - 31;
    let step = data.get(trailer + 1).map_or(0, |&s| usize::from(s));
    let Some(index) = data.get(trailer + 6..trailer + 10) else {
        return;
    };
    let index = index
        .iter()
        .rev()
        .fold(0, |n, &b| (n << 8) | usize::from(b));
    let slot = index + restart * step;
    if entries.len() > length {
        return;
    }
    if let Some(target) = data.get_mut(at..at + entries.len()) {
        target.copy_from_slice(entries);
    }
    if let (Some(target), Some(source)) = (
        data.get_mut(slot..slot + step),
        at.to_le_bytes().get(..step),
    ) {
        target.copy_from_slice(source);
    }
}

#[test]
#[ignore = "fails: verify() does not check the binary index of blocks"]
fn a_key_added_behind_the_binary_index_is_detected() -> TestResult {
    let dir = TempDir::new()?;
    let table = table_with_values(dir.path(), 20)?;
    patch_blocks(&table, DATA_BLOCK, |data| {
        if value_spans(data).len() == 20 {
            let rest = ["k18x".to_owned(), "k19".to_owned()];
            plant(data, 0, 1, &shadow("k18!", &rest));
        }
    })?;
    patch_blocks(&table, FILTER_BLOCK, |data| {
        if let Some(bits) = data.get_mut(22..) {
            bits.fill(0xff);
        }
    })?;
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    let reader = db.snapshot();
    assert!(!scanned(reader.iter(&index))?.contains(&b"k18x".to_vec()));
    assert!(
        reader.contains_key(&index, b"k18x")?,
        "the tampering has an effect"
    );
    assert!(is_corruption(&reader.verify(&index)));
    Ok(())
}

#[test]
#[ignore = "fails: verify() does not check the binary index of blocks"]
fn keys_hidden_from_range_removals_by_the_binary_index_are_detected() -> TestResult {
    let dir = TempDir::new()?;
    let table = table_with_values(dir.path(), 40)?;
    patch_blocks(&table, DATA_BLOCK, |data| {
        if value_spans(data).len() == 40 {
            let rest = (31..40).map(|i| format!("k{i}")).collect::<Vec<_>>();
            plant(data, 1, 1, &shadow("k2~", &["k30".to_owned()]));
            plant(data, 0, 2, &shadow("k30~", &rest));
        }
    })?;
    let db = open(dir.path())?;
    let index = db.column_family("index")?;
    assert_eq!(
        scanned(db.snapshot().scan_prefix(&index, b"k3"))?.len(),
        2,
        "the tampering has an effect"
    );
    let mut t = db.start_transaction()?;
    t.remove_range(&index, b"k3", b"k4");
    t.commit()?;
    let left = scanned(db.snapshot().iter(&index))?
        .into_iter()
        .filter(|key| key.starts_with(b"k3"))
        .count();
    assert!(left > 0, "the removal missed keys");
    assert!(is_corruption(&verify(&db, "index")));
    Ok(())
}
