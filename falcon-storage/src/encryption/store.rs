//! Where wrapped data keys live: the [`DekStore`] port, and an in-memory
//! store for tests, examples and memory-backed deployments.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use jiff::civil::Date;

use crate::error::EncryptionError;
use crate::key_vault::KekId;

/// The id of a data key, named in the header of everything it seals: 16
/// random bytes, written as 32 lowercase hex characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DekId([u8; 16]);

impl DekId {
    /// A fresh random id.
    #[must_use]
    pub fn random() -> Self {
        let mut id = [0u8; 16];
        rand::fill(&mut id);
        Self(id)
    }

    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl std::fmt::Display for DekId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl std::fmt::Debug for DekId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DekId({self})")
    }
}

impl std::str::FromStr for DekId {
    type Err = EncryptionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut id = [0u8; 16];
        hex::decode_to_slice(s, &mut id)
            .map_err(|e| EncryptionError::KeyStore(format!("malformed data key id {s:?}: {e}")))?;
        Ok(Self(id))
    }
}

/// One data key as stored: sealed under the master key `kek_id` names.
#[derive(Clone, PartialEq, Eq)]
pub struct WrappedDek {
    pub id: DekId,
    /// A camera id, or `system` ([`crate::KeyScope::as_scope_str`]).
    pub scope: String,
    /// The UTC day it seals for.
    pub day: Date,
    pub kek_id: KekId,
    /// `[24-byte nonce | 32-byte key sealed | 16-byte tag]`.
    pub wrapped: Vec<u8>,
}

impl std::fmt::Debug for WrappedDek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WrappedDek")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("day", &self.day)
            .field("kek_id", &self.kek_id)
            .finish_non_exhaustive()
    }
}

/// Persistence for wrapped data keys. The server's is the database
/// (`data_keys`, adr/0049); it never sees a key in the clear.
#[async_trait]
pub trait DekStore: Send + Sync + 'static {
    /// The key with this id, if any.
    async fn get(&self, id: DekId) -> Result<Option<WrappedDek>, EncryptionError>;
    /// The key of this scope and day, if any.
    async fn find(&self, scope: &str, day: Date) -> Result<Option<WrappedDek>, EncryptionError>;
    /// Store `dek` unless its scope and day already have a key, and return
    /// the key that holds them.
    async fn insert_or_get(&self, dek: &WrappedDek) -> Result<WrappedDek, EncryptionError>;
    /// Every key.
    async fn list(&self) -> Result<Vec<WrappedDek>, EncryptionError>;
    /// Replace a key's wrapping when it is still under `from`; returns
    /// whether it was.
    async fn rewrap(
        &self,
        id: DekId,
        from: KekId,
        to: KekId,
        wrapped: &[u8],
    ) -> Result<bool, EncryptionError>;
}

/// A [`DekStore`] in memory: what it holds dies with it.
#[derive(Debug, Default)]
pub struct MemoryDekStore {
    keys: Mutex<BTreeMap<DekId, WrappedDek>>,
}

impl MemoryDekStore {
    fn keys(&self) -> std::sync::MutexGuard<'_, BTreeMap<DekId, WrappedDek>> {
        self.keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl DekStore for MemoryDekStore {
    async fn get(&self, id: DekId) -> Result<Option<WrappedDek>, EncryptionError> {
        Ok(self.keys().get(&id).cloned())
    }

    async fn find(&self, scope: &str, day: Date) -> Result<Option<WrappedDek>, EncryptionError> {
        Ok(self
            .keys()
            .values()
            .find(|k| k.scope == scope && k.day == day)
            .cloned())
    }

    async fn insert_or_get(&self, dek: &WrappedDek) -> Result<WrappedDek, EncryptionError> {
        let mut keys = self.keys();
        if let Some(existing) = keys
            .values()
            .find(|k| k.scope == dek.scope && k.day == dek.day)
        {
            return Ok(existing.clone());
        }
        keys.insert(dek.id, dek.clone());
        Ok(dek.clone())
    }

    async fn list(&self) -> Result<Vec<WrappedDek>, EncryptionError> {
        Ok(self.keys().values().cloned().collect())
    }

    async fn rewrap(
        &self,
        id: DekId,
        from: KekId,
        to: KekId,
        wrapped: &[u8],
    ) -> Result<bool, EncryptionError> {
        Ok(match self.keys().get_mut(&id) {
            Some(key) if key.kek_id == from => {
                key.kek_id = to;
                key.wrapped = wrapped.to_vec();
                true
            }
            _ => false,
        })
    }
}
