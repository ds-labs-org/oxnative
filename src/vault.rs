//! Encrypted-at-rest column families (feature `vault`).

use crate::{KvError, META_KEYSPACE, STORE_ID_KEY, VAULT_CHECK_KEY};

pub(crate) mod set_hash;
pub(crate) mod table_check;
use chacha20poly1305::aead::rand_core::RngCore;
use chacha20poly1305::aead::{Aead, KeyInit, OsRng, Payload};
use chacha20poly1305::{AeadCore, Key, XChaCha20Poly1305, XNonce};
use std::fmt;
use std::sync::Arc;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Sealed values of databases without a store id, created before it existed.
const UNBOUND_VERSION: u8 = 1;
/// Sealed values bound to the store id of their database.
const BOUND_VERSION: u8 = 2;
/// Identifies the key that sealed a value. Always 0 for now, reserved so that
/// key rotation can be added without changing the sealed format.
const KEY_ID: u8 = 0;
const HEADER_LEN: usize = 2;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

/// Bytes added to a plaintext value by [`seal`]: header (format version and
/// key id), nonce and authentication tag.
pub(crate) const SEAL_OVERHEAD: usize = HEADER_LEN + NONCE_LEN + TAG_LEN;

/// Random identifier of a database. It is part of what every sealed value is
/// authenticated with, so a value only opens in the database it was written in.
pub(crate) type StoreId = [u8; 16];

pub(crate) fn new_store_id() -> StoreId {
    let mut id = StoreId::default();
    OsRng.fill_bytes(&mut id);
    id
}

/// The store id as found in the metadata.
pub(crate) fn parse_store_id(stored: Option<&[u8]>) -> Result<Option<StoreId>, KvError> {
    stored
        .map(|id| {
            StoreId::try_from(id).map_err(|_| {
                let key = String::from_utf8_lossy(STORE_ID_KEY);
                KvError::corruption(format!("the {key} record is damaged"))
            })
        })
        .transpose()
}

/// A 32-byte encryption key, zeroized on drop.
#[derive(Clone)]
pub struct VaultKey([u8; 32]);

impl VaultKey {
    /// Wraps raw key bytes.
    #[must_use]
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Zeroize for VaultKey {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for VaultKey {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for VaultKey {}

impl TryFrom<&[u8]> for VaultKey {
    type Error = KvError;

    fn try_from(bytes: &[u8]) -> Result<Self, KvError> {
        let key = <[u8; 32]>::try_from(bytes).map_err(|_| {
            KvError::other(format!(
                "a vault key must be exactly 32 bytes, got {}",
                bytes.len()
            ))
        })?;
        Ok(Self(key))
    }
}

impl fmt::Debug for VaultKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultKey(<redacted>)")
    }
}

/// Which column families are vaulted, and the key protecting them.
#[derive(Clone, Debug)]
pub struct VaultOptions {
    /// Key encrypting the values of the vault column families.
    pub key: VaultKey,
    /// Names of the column families whose values are encrypted.
    pub vault_column_families: Vec<&'static str>,
    /// Names of the column families whose set of keys is authenticated:
    /// [`crate::Reader::verify`] detects added and removed keys.
    pub authenticated_column_families: Vec<&'static str>,
}

/// Encrypts and decrypts the values of one vault column family.
#[derive(Clone)]
pub(crate) struct Seal {
    key: Arc<VaultKey>,
    column_family: &'static str,
    store: Option<StoreId>,
}

impl Seal {
    pub(crate) fn new(
        key: Arc<VaultKey>,
        column_family: &'static str,
        store: Option<StoreId>,
    ) -> Self {
        Self {
            key,
            column_family,
            store,
        }
    }

    pub(crate) fn column_family(&self) -> &'static str {
        self.column_family
    }

    pub(crate) fn seal(&self, record_key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, KvError> {
        let store = self.store.as_ref();
        seal(&self.key, store, self.column_family, record_key, plaintext)
    }

    pub(crate) fn open(&self, record_key: &[u8], sealed: &[u8]) -> Result<Vec<u8>, KvError> {
        let store = self.store.as_ref();
        open(&self.key, store, self.column_family, record_key, sealed)
    }
}

const CHECK_PLAINTEXT: &[u8] = b"oxnative vault key check";

/// Canonical encoding of a set of vault column family names: sorted, without
/// duplicates, each name prefixed by its length.
pub(crate) fn encode_column_families(names: &[&str]) -> Result<Vec<u8>, KvError> {
    let mut sorted = names.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut encoded = Vec::new();
    for name in sorted {
        let len = u8::try_from(name.len())
            .map_err(|_| KvError::other(format!("column family name {name:?} too long")))?;
        encoded.push(len);
        encoded.extend_from_slice(name.as_bytes());
    }
    Ok(encoded)
}

/// What the key check is bound to: the vault column families and, if any, the
/// authenticated ones, both as encoded by [`encode_column_families`].
pub(crate) fn checked_sets(vault: &[u8], authenticated: &[u8]) -> Vec<u8> {
    let mut sets = vault.to_vec();
    if !authenticated.is_empty() {
        // No name is empty, so a zero length cannot be one of the first list
        sets.push(0);
        sets.extend_from_slice(authenticated);
    }
    sets
}

/// Location of the key check, which binds it to the column family sets.
fn check_location(column_families: &[u8]) -> Vec<u8> {
    let mut location = VAULT_CHECK_KEY.to_vec();
    location.extend_from_slice(column_families);
    location
}

/// Builds the value stored to recognize the key at the next open: a sealed
/// constant, bound to its location and to the encoded vault column family set,
/// so it differs on every database.
pub(crate) fn new_check(
    key: &VaultKey,
    store: Option<&StoreId>,
    column_families: &[u8],
) -> Result<Vec<u8>, KvError> {
    seal(
        key,
        store,
        META_KEYSPACE,
        &check_location(column_families),
        CHECK_PLAINTEXT,
    )
}

/// Checks `key` against a stored key check for the stored column family set.
pub(crate) fn verify_check(
    key: &VaultKey,
    store: Option<&StoreId>,
    column_families: &[u8],
    stored: &[u8],
) -> Result<(), KvError> {
    let location = check_location(column_families);
    match open(key, store, META_KEYSPACE, &location, stored) {
        Ok(plaintext) if plaintext == CHECK_PLAINTEXT => Ok(()),
        _ => Err(KvError::other(
            "wrong vault key, or the vault key check is damaged",
        )),
    }
}

/// Associated data binding a value to its database, column family and record
/// key. The header says whether there is a store id, which has a fixed length,
/// and the column family length prefix keeps the encoding unambiguous.
fn associated_data(
    header: [u8; HEADER_LEN],
    store: Option<&StoreId>,
    column_family: &str,
    record_key: &[u8],
) -> Result<Vec<u8>, KvError> {
    let cf_len = u64::try_from(column_family.len())
        .map_err(|_| KvError::other("column family name too long"))?;
    let mut aad = Vec::with_capacity(HEADER_LEN + 8 + column_family.len() + record_key.len());
    aad.extend_from_slice(&header);
    if let Some(store) = store {
        aad.extend_from_slice(store);
    }
    aad.extend_from_slice(&cf_len.to_le_bytes());
    aad.extend_from_slice(column_family.as_bytes());
    aad.extend_from_slice(record_key);
    Ok(aad)
}

/// Format version and key id at the start of the values of a database.
fn header(store: Option<&StoreId>) -> [u8; HEADER_LEN] {
    let version = if store.is_some() {
        BOUND_VERSION
    } else {
        UNBOUND_VERSION
    };
    [version, KEY_ID]
}

/// Encrypts `plaintext` as `header || nonce || ciphertext || tag` with a fresh
/// random nonce.
pub(crate) fn seal(
    key: &VaultKey,
    store: Option<&StoreId>,
    column_family: &str,
    record_key: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, KvError> {
    let header = header(store);
    let aad = associated_data(header, store, column_family, record_key)?;
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key.as_bytes()));
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| KvError::other("vault encryption failed"))?;
    let mut sealed = Vec::with_capacity(HEADER_LEN + NONCE_LEN + ciphertext.len());
    sealed.extend_from_slice(&header);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// Decrypts a value produced by [`seal`]. Any failure (wrong key, tampering,
/// wrong location or database, malformed input) is reported as corruption.
pub(crate) fn open(
    key: &VaultKey,
    store: Option<&StoreId>,
    column_family: &str,
    record_key: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, KvError> {
    let corrupt = || KvError::corruption("vault value cannot be decrypted");
    if sealed.len() < SEAL_OVERHEAD {
        return Err(corrupt());
    }
    let (header, rest) = sealed.split_at(HEADER_LEN);
    let found = <[u8; HEADER_LEN]>::try_from(header).map_err(|_| corrupt())?;
    let header = self::header(store);
    if found != header {
        return Err(corrupt());
    }
    let (nonce, ciphertext) = rest.split_at(NONCE_LEN);
    let aad = associated_data(header, store, column_family, record_key)?;
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key.as_bytes()));
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| corrupt())
}

#[cfg(test)]
mod backup_sst_tests;
#[cfg(test)]
mod fork_p0_tests;
#[cfg(test)]
mod open_tests;
#[cfg(test)]
mod rw_tests;
#[cfg(test)]
mod set_hash_tests;
#[cfg(test)]
mod store_id_tests;
#[cfg(test)]
mod tests;
