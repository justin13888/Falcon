//! What the database records about each store.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::StorageError;
use crate::storage::StorageKey;

/// One open of a store. The sequence orders opens; the id tells apart two
/// opens with one sequence, made by two copies of one database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreOpen {
    pub sequence: u64,
    pub id: Uuid,
}

/// One store as the database records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRecord {
    pub id: Uuid,
    pub location: String,
    /// `None` until its first open completes.
    pub last_open: Option<StoreOpen>,
}

/// How long a claim outlives a process that died holding it. Longer than an
/// open can take, whose marker writes are bounded.
pub const CLAIM_LEASE: Duration = Duration::from_secs(120);

/// The database's side of store identity. Processes that share a database
/// share its ledger.
#[async_trait]
pub trait StoreLedger: Send + Sync + 'static {
    /// The database's own id: the same for as long as it exists, and in
    /// every backup of it.
    async fn database_id(&self) -> Result<Uuid, StorageError>;
    /// The store recorded at `location`.
    async fn at(&self, location: &str) -> Result<Option<StoreRecord>, StorageError>;
    /// The store with this id.
    async fn get(&self, id: Uuid) -> Result<Option<StoreRecord>, StorageError>;
    /// Record `id` as the store at `location`, never yet opened, unless one
    /// is recorded there, and return whichever is.
    async fn insert_or_get(&self, location: &str, id: Uuid) -> Result<StoreRecord, StorageError>;
    /// Record `id` as the store at `location`, never yet opened and claimed
    /// by `claim`, replacing whatever was recorded there.
    async fn replace(&self, location: &str, id: Uuid, claim: Uuid) -> Result<(), StorageError>;
    /// Record that store `id` is now found at `location`.
    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), StorageError>;
    /// Claim the right to open `id`, unless another claim younger than
    /// [`CLAIM_LEASE`] holds it. Returns whether `claim` now holds it. Only
    /// the holder writes the store's marker.
    async fn claim(&self, id: Uuid, claim: Uuid) -> Result<bool, StorageError>;
    /// Record `open` as the last completed open of `id` while `claim` holds
    /// it, and return whether it did.
    async fn complete_open(
        &self,
        id: Uuid,
        claim: Uuid,
        open: StoreOpen,
    ) -> Result<bool, StorageError>;
    /// Give up `claim`, if it still holds `id`.
    async fn release(&self, id: Uuid, claim: Uuid) -> Result<(), StorageError>;
    /// Whether the database indexes any of these objects.
    async fn knows_any(&self, keys: &[StorageKey]) -> Result<bool, StorageError>;
}

/// A ledger in memory, for tests and examples. Its claims never go stale.
#[derive(Debug)]
pub struct MemoryStoreLedger {
    database: Uuid,
    stores: Mutex<HashMap<Uuid, StoreRecord>>,
    claims: Mutex<HashMap<Uuid, Uuid>>,
    footage: Mutex<HashSet<StorageKey>>,
}

impl Default for MemoryStoreLedger {
    fn default() -> Self {
        Self {
            database: Uuid::now_v7(),
            stores: Mutex::default(),
            claims: Mutex::default(),
            footage: Mutex::default(),
        }
    }
}

impl MemoryStoreLedger {
    /// An independent copy, as a database backup is.
    #[must_use]
    pub fn backup(&self) -> Self {
        Self {
            database: self.database,
            stores: Mutex::new(self.stores.lock().clone()),
            claims: Mutex::default(),
            footage: Mutex::new(self.footage.lock().clone()),
        }
    }

    /// Index `key`, as recording it would.
    pub fn index(&self, key: StorageKey) {
        self.footage.lock().insert(key);
    }
}

#[async_trait]
impl StoreLedger for MemoryStoreLedger {
    async fn database_id(&self) -> Result<Uuid, StorageError> {
        Ok(self.database)
    }

    async fn at(&self, location: &str) -> Result<Option<StoreRecord>, StorageError> {
        let stores = self.stores.lock();
        Ok(stores.values().find(|s| s.location == location).cloned())
    }

    async fn get(&self, id: Uuid) -> Result<Option<StoreRecord>, StorageError> {
        Ok(self.stores.lock().get(&id).cloned())
    }

    async fn insert_or_get(&self, location: &str, id: Uuid) -> Result<StoreRecord, StorageError> {
        let mut stores = self.stores.lock();
        if let Some(store) = stores.values().find(|s| s.location == location) {
            return Ok(store.clone());
        }
        let record = StoreRecord {
            id,
            location: location.to_string(),
            last_open: None,
        };
        stores.insert(id, record.clone());
        Ok(record)
    }

    async fn replace(&self, location: &str, id: Uuid, claim: Uuid) -> Result<(), StorageError> {
        self.stores.lock().retain(|_, s| s.location != location);
        self.insert_or_get(location, id).await?;
        self.claims.lock().insert(id, claim);
        Ok(())
    }

    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), StorageError> {
        if let Some(store) = self.stores.lock().get_mut(&id) {
            store.location = location.to_string();
        }
        Ok(())
    }

    async fn claim(&self, id: Uuid, claim: Uuid) -> Result<bool, StorageError> {
        Ok(*self.claims.lock().entry(id).or_insert(claim) == claim)
    }

    async fn complete_open(
        &self,
        id: Uuid,
        claim: Uuid,
        open: StoreOpen,
    ) -> Result<bool, StorageError> {
        if self.claims.lock().get(&id) != Some(&claim) {
            return Ok(false);
        }
        match self.stores.lock().get_mut(&id) {
            Some(store) => {
                store.last_open = Some(open);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn release(&self, id: Uuid, claim: Uuid) -> Result<(), StorageError> {
        self.claims.lock().retain(|k, v| *k != id || *v != claim);
        Ok(())
    }

    async fn knows_any(&self, keys: &[StorageKey]) -> Result<bool, StorageError> {
        let footage = self.footage.lock();
        Ok(keys.iter().any(|key| footage.contains(key)))
    }
}
