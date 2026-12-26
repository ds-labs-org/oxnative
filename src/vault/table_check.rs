//! Checks that reads which seek into a column family agree with reads which
//! iterate over it (#38).
//!
//! A range or prefix read jumps into each table by binary search and merges
//! the tables, deletion markers included. It returns what a full iteration
//! returns only if the tables are what their writer makes them: the checksums
//! are not keyed, so someone with access to the files can write anything.

use crate::KvError;
use fjall::{AbstractTree, Slice};
use lsm_tree::table::{Block, BlockHandle, IndexBlock};
use std::fs::File;

/// Fails unless, in every table of `keyspace`, the entries are in order, within
/// the key range the table declares and found by seeking to them, a seek past
/// an index separator finds the next key, and the tables of a run follow each
/// other.
///
/// Entries in memory are ordered by construction and are not checked.
pub(crate) fn check(keyspace: &fjall::Keyspace) -> Result<(), KvError> {
    let version = keyspace.tree.current_version();
    for run in version.iter_levels().flat_map(|level| level.iter()) {
        let mut end_of_previous = None;
        for table in run.iter() {
            let range = &table.metadata.key_range;
            if end_of_previous.is_some_and(|end| end >= range.min()) {
                return Err(damaged("the tables of a run overlap"));
            }
            end_of_previous = Some(range.max());

            let mut separators = separators(table)?.into_iter().peekable();

            // User key and sequence number of the previous entry
            let mut previous = None;
            for entry in table.iter() {
                let entry = entry.map_err(from_table)?;
                let (key, seqno) = (entry.key.user_key, entry.key.seqno);
                if key < *range.min() || key > *range.max() {
                    return Err(damaged("a key is outside the range of its table"));
                }
                // Keys ascending, the versions of one key newest first
                let new_key = match &previous {
                    Some((last, last_seqno)) => {
                        if key < *last || (key == *last && seqno >= *last_seqno) {
                            return Err(damaged("the keys of a table are out of order"));
                        }
                        key != *last
                    }
                    None => true,
                };
                if new_key {
                    // Bounded on both sides, so that both seeks are exercised
                    let found = table.range(key.clone()..=key.clone()).next();
                    let found = found.transpose().map_err(from_table)?;
                    if found.is_none_or(|found| found.key.user_key != key) {
                        return Err(damaged("a seek does not find a key of a table"));
                    }
                }
                // A part of a two-level index ends a scan which starts past
                // its separators: the shortest such bound must reach this key
                while let Some(separator) = separators.next_if(|separator| *separator < key) {
                    let mut past = separator.to_vec();
                    past.push(0);
                    let found = table.range(Slice::from(past)..).next();
                    let found = found.transpose().map_err(from_table)?;
                    if found.is_none_or(|found| found.key.user_key != key) {
                        return Err(damaged("a seek past an index entry skips keys"));
                    }
                }
                previous = Some((key, seqno));
            }
        }
    }
    Ok(())
}

/// The separators of both levels of the index of a table, sorted: the last key
/// of each block, and of each part of a two-level index. They are read from the
/// file, as the table does not expose them.
fn separators(table: &lsm_tree::Table) -> Result<Vec<Slice>, KvError> {
    let file = File::open(&*table.path)?;
    let compression = table.metadata.index_block_compression;
    // Each entry of an index block: a separator, and the block it ends
    let entries = |handle: BlockHandle| -> Result<Vec<(Slice, BlockHandle)>, KvError> {
        let block = Block::from_file(&file, handle, compression).map_err(from_table)?;
        let block = IndexBlock::new(block);
        let data = &block.inner.data;
        let part = |(start, end): (usize, usize)| {
            data.get(start..end)
                .ok_or_else(|| damaged("an index block of a table is damaged"))
        };
        block
            .iter()
            .map(|entry| {
                let prefix = entry.prefix.map_or(Ok(&[][..]), |p| part((p.0, p.1)))?;
                let rest = part((entry.end_key.0, entry.end_key.1))?;
                let separator = Slice::from([prefix, rest].concat());
                Ok((separator, BlockHandle::new(entry.offset, entry.size)))
            })
            .collect()
    };
    let mut separators = Vec::new();
    for (separator, block) in entries(table.regions.tli)? {
        separators.push(separator);
        if table.regions.index.is_some() {
            separators.extend(entries(block)?.into_iter().map(|(separator, _)| separator));
        }
    }
    separators.sort_unstable();
    separators.dedup();
    Ok(separators)
}

fn damaged(what: &str) -> KvError {
    KvError::corruption(format!("{what}: range and prefix reads could miss keys"))
}

fn from_table(error: fjall::LsmError) -> KvError {
    fjall::Error::from(error).into()
}
