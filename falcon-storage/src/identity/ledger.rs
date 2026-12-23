//! What the database records about each store.

use std::collections::{HashMap, HashSet};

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

/// The database's side of store identity.
#[async_trait]
pub trait StoreLedger: Send + Sync + 'static {
    /// The database's own id: the same for as long as it exists, and in
    /// every backup of it.
    async fn database_id(&self) -> Result<Uuid, StorageError>;
    /// The store recorded at `location`.
    async fn at(&self, location: &str) -> Result<Option<StoreRecord>, StorageError>;
    /// The store with this id.
    async fn get(&self, id: Uuid) -> Result<Option<StoreRecord>, StorageError>;
    /// Record `id` as the store at `location`, never yet opened, replacing
    /// whatever was recorded there.
    async fn assign(&self, location: &str, id: Uuid) -> Result<(), StorageError>;
    /// Record that store `id` is now found at `location`.
    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), StorageError>;
    /// Record `open` as the last completed open of `id` if `previous` still
    /// is, and return whether it was.
    async fn complete_open(
        &self,
        id: Uuid,
        previous: Option<StoreOpen>,
        open: StoreOpen,
    ) -> Result<bool, StorageError>;
    /// Whether the database indexes any of these objects.
    async fn knows_any(&self, keys: &[StorageKey]) -> Result<bool, StorageError>;
}

/// A ledger in memory, for tests and examples.
#[derive(Debug)]
pub struct MemoryStoreLedger {
    database: Uuid,
    stores: Mutex<HashMap<Uuid, StoreRecord>>,
    footage: Mutex<HashSet<StorageKey>>,
}

impl Default for MemoryStoreLedger {
    fn default() -> Self {
        Self {
            database: Uuid::now_v7(),
            stores: Mutex::default(),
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

    async fn assign(&self, location: &str, id: Uuid) -> Result<(), StorageError> {
        let mut stores = self.stores.lock();
        stores.retain(|_, s| s.location != location);
        let record = StoreRecord {
            id,
            location: location.to_string(),
            last_open: None,
        };
        stores.insert(id, record);
        Ok(())
    }

    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), StorageError> {
        if let Some(store) = self.stores.lock().get_mut(&id) {
            store.location = location.to_string();
        }
        Ok(())
    }

    async fn complete_open(
        &self,
        id: Uuid,
        previous: Option<StoreOpen>,
        open: StoreOpen,
    ) -> Result<bool, StorageError> {
        match self.stores.lock().get_mut(&id) {
            Some(store) if store.last_open == previous => {
                store.last_open = Some(open);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn knows_any(&self, keys: &[StorageKey]) -> Result<bool, StorageError> {
        let footage = self.footage.lock();
        Ok(keys.iter().any(|key| footage.contains(key)))
    }
}
