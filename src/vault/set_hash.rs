//! Keyed hash of the set of keys of each authenticated column family (#38).
//!
//! For each one, the count of keys and the XOR of `HMAC-SHA256` over every key.
//! Adding and removing a key are the same XOR and order does not matter, so a
//! commit updates it without reading the column family. XOR hashes can be forged
//! by someone who knows the value of each element: here the MAC key is secret
//! and the result is sealed.
//!
//! One sealed record holds all of them, so that an old value of one cannot be
//! combined with newer values of the others.

use super::{Seal, VaultKey};
use crate::{KvError, META_KEYSPACE, SET_HASH_KEY, SET_KEY_KEY};
use chacha20poly1305::aead::OsRng;
use chacha20poly1305::aead::rand_core::RngCore;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::sync::Arc;
use zeroize::Zeroizing;

const DOMAIN: &[u8] = b"oxnative-set-v1\0";
const ENTRY_LEN: usize = 8 + 32;

/// Count and hash of the keys of one column family.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SetHash {
    count: u64,
    hash: [u8; 32],
}

/// The set hashes of all authenticated column families.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Record(Vec<SetHash>);

/// What computes, seals and checks the set hashes of one database.
pub(crate) struct SetHashes {
    mac_key: Zeroizing<[u8; 32]>,
    /// Seals the records of the metadata keyspace.
    seal: Seal,
    meta: fjall::Keyspace,
    /// Sorted names of the authenticated column families.
    names: Vec<&'static str>,
}

/// The sealed records a new database starts with: its MAC key and the hashes
/// of `column_families` empty sets.
pub(crate) fn new_records(
    seal: &Seal,
    column_families: usize,
) -> Result<(Vec<u8>, Vec<u8>), KvError> {
    let mut mac_key = Zeroizing::new([0; 32]);
    OsRng.fill_bytes(&mut *mac_key);
    let empty = Record(vec![SetHash::default(); column_families]);
    Ok((
        seal.seal(SET_KEY_KEY, &*mac_key)?,
        seal.seal(SET_HASH_KEY, &empty.encode())?,
    ))
}

/// Seals records of the metadata keyspace.
pub(crate) fn meta_seal(key: Arc<VaultKey>, store: [u8; 16]) -> Seal {
    Seal::new(key, META_KEYSPACE, Some(store))
}

impl SetHashes {
    /// `names` must be sorted and without duplicates.
    pub(crate) fn open(
        seal: Seal,
        meta: fjall::Keyspace,
        names: Vec<&'static str>,
    ) -> Result<Self, KvError> {
        let stored = meta
            .get(SET_KEY_KEY)?
            .ok_or_else(|| KvError::corruption("the set hash key is missing"))?;
        let opened = Zeroizing::new(seal.open(SET_KEY_KEY, &stored)?);
        let mac_key = <[u8; 32]>::try_from(opened.as_slice())
            .map_err(|_| KvError::corruption("the set hash key is damaged"))?;
        Ok(Self {
            mac_key: Zeroizing::new(mac_key),
            seal,
            meta,
            names,
        })
    }

    /// Where the records are.
    pub(crate) fn meta(&self) -> &fjall::Keyspace {
        &self.meta
    }

    /// Position in the records of a column family, if it is authenticated.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| *n == name)
    }

    pub(crate) fn read(&self, stored: Option<&[u8]>) -> Result<Record, KvError> {
        // Never start over from empty hashes: that would accept any content
        let stored = stored.ok_or_else(|| KvError::corruption("the set hash record is missing"))?;
        let opened = self.seal.open(SET_HASH_KEY, stored)?;
        let (entries, rest) = opened.as_chunks::<ENTRY_LEN>();
        if !rest.is_empty() || entries.len() != self.names.len() {
            return Err(KvError::corruption("the set hash record is damaged"));
        }
        Ok(Record(
            entries
                .iter()
                .map(|entry| {
                    let mut set = SetHash::default();
                    let (count, hash) = entry.split_at(8);
                    let mut bytes = [0; 8];
                    bytes.copy_from_slice(count);
                    set.count = u64::from_le_bytes(bytes);
                    set.hash.copy_from_slice(hash);
                    set
                })
                .collect(),
        ))
    }

    pub(crate) fn seal(&self, record: &Record) -> Result<Vec<u8>, KvError> {
        self.seal.seal(SET_HASH_KEY, &record.encode())
    }

    /// Accounts for `key` entering or leaving the column family at `position`.
    pub(crate) fn toggle(
        &self,
        record: &mut Record,
        position: usize,
        key: &[u8],
        added: bool,
    ) -> Result<(), KvError> {
        let element = self.element(position, key)?;
        let set = record.set_mut(position)?;
        // Wrapping: files changed from outside must give a mismatch, not a panic
        set.count = if added {
            set.count.wrapping_add(1)
        } else {
            set.count.wrapping_sub(1)
        };
        for (byte, other) in set.hash.iter_mut().zip(element) {
            *byte ^= other;
        }
        Ok(())
    }

    /// Fails unless `keys` are those of the column family at `position`
    /// according to `record`.
    pub(crate) fn check<K: AsRef<[u8]>>(
        &self,
        record: &mut Record,
        position: usize,
        keys: impl Iterator<Item = Result<K, KvError>>,
    ) -> Result<(), KvError> {
        for key in keys {
            self.toggle(record, position, key?.as_ref(), false)?;
        }
        if *record.set_mut(position)? == SetHash::default() {
            return Ok(());
        }
        let name = self.names.get(position).copied().unwrap_or_default();
        Err(KvError::corruption(format!(
            "keys of the column family {name} were added or removed outside of the database"
        )))
    }

    fn element(&self, position: usize, key: &[u8]) -> Result<[u8; 32], KvError> {
        let name = self
            .names
            .get(position)
            .ok_or_else(|| KvError::other("internal error: unknown set hash"))?;
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&*self.mac_key)
            .map_err(|_| KvError::other("internal error: invalid set hash key"))?;
        mac.update(DOMAIN);
        // Column family names are checked to fit in a byte
        mac.update(&[u8::try_from(name.len()).unwrap_or(u8::MAX)]);
        mac.update(name.as_bytes());
        mac.update(key);
        Ok(mac.finalize().into_bytes().into())
    }
}

impl Record {
    fn set_mut(&mut self, position: usize) -> Result<&mut SetHash, KvError> {
        self.0
            .get_mut(position)
            .ok_or_else(|| KvError::other("internal error: unknown set hash"))
    }

    fn encode(&self) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(self.0.len() * ENTRY_LEN);
        for set in &self.0 {
            encoded.extend_from_slice(&set.count.to_le_bytes());
            encoded.extend_from_slice(&set.hash);
        }
        encoded
    }
}
