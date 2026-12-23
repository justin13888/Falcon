//! The database as falcon-storage's [`StoreLedger`].

use std::sync::Arc;

use async_trait::async_trait;
use falcon_db::{
    ChunkRepo, DbError, RecordingRepo, Repositories, StoreIdentityRepo, StoreOpenRow, StoreRow,
};
use falcon_record::recording_of_key;
use falcon_storage::{CLAIM_LEASE, StorageError, StorageKey, StoreLedger, StoreOpen, StoreRecord};
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

/// The `stores`, `chunks` and `recordings` tables.
pub(super) struct DbStoreLedger {
    stores: Arc<dyn StoreIdentityRepo>,
    chunks: Arc<dyn ChunkRepo>,
    recordings: Arc<dyn RecordingRepo>,
}

impl DbStoreLedger {
    pub(super) fn new(repos: &Repositories) -> Self {
        Self {
            stores: repos.stores.clone(),
            chunks: repos.chunks.clone(),
            recordings: repos.recordings.clone(),
        }
    }
}

fn failed(e: DbError) -> StorageError {
    StorageError::Ledger(e.to_string())
}

fn from_row(row: StoreRow) -> StoreRecord {
    StoreRecord {
        id: row.id,
        location: row.location,
        last_open: row.last_open.map(|open| StoreOpen {
            sequence: open.sequence,
            id: open.id,
        }),
    }
}

#[async_trait]
impl StoreLedger for DbStoreLedger {
    async fn database_id(&self) -> Result<Uuid, StorageError> {
        self.stores.database_id().await.map_err(failed)
    }

    async fn at(&self, location: &str) -> Result<Option<StoreRecord>, StorageError> {
        let row = self.stores.at(location).await.map_err(failed)?;
        Ok(row.map(from_row))
    }

    async fn get(&self, id: Uuid) -> Result<Option<StoreRecord>, StorageError> {
        let row = self.stores.get(id).await.map_err(failed)?;
        Ok(row.map(from_row))
    }

    async fn insert_or_get(&self, location: &str, id: Uuid) -> Result<StoreRecord, StorageError> {
        let row = self.stores.insert_or_get(location, id).await;
        row.map(from_row).map_err(failed)
    }

    async fn replace(&self, location: &str, id: Uuid, claim: Uuid) -> Result<(), StorageError> {
        let replaced = self.stores.replace(location, id, claim).await;
        replaced.map_err(failed)
    }

    async fn relocate(&self, id: Uuid, location: &str) -> Result<(), StorageError> {
        self.stores.relocate(id, location).await.map_err(failed)
    }

    async fn claim(&self, id: Uuid, claim: Uuid) -> Result<bool, StorageError> {
        let stale_before = SignedDuration::try_from(CLAIM_LEASE)
            .ok()
            .and_then(|lease| Timestamp::now().checked_sub(lease).ok())
            .unwrap_or(Timestamp::MIN);
        let claimed = self.stores.claim(id, claim, stale_before).await;
        claimed.map_err(failed)
    }

    async fn complete_open(
        &self,
        id: Uuid,
        claim: Uuid,
        open: StoreOpen,
    ) -> Result<bool, StorageError> {
        let row = StoreOpenRow {
            sequence: open.sequence,
            id: open.id,
        };
        let completed = self.stores.complete_open(id, claim, row).await;
        completed.map_err(failed)
    }

    async fn release(&self, id: Uuid, claim: Uuid) -> Result<(), StorageError> {
        self.stores.release(id, claim).await.map_err(failed)
    }

    /// Stops at the first object known, so a store of this database's costs
    /// about one query.
    async fn knows_any(&self, keys: &[StorageKey]) -> Result<bool, StorageError> {
        for key in keys {
            // An init segment has no chunk row, but its recording's outlives
            // every chunk: all that is left of a fallback used once.
            let known = if key.as_str().ends_with("/init.m4s") {
                match recording_of_key(key.as_str()) {
                    Some(id) => self.recordings.get(id).await.map_err(failed)?.is_some(),
                    None => false,
                }
            } else {
                let chunk = self.chunks.get(key.as_str()).await.map_err(failed)?;
                chunk.is_some()
            };
            if known {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
