//! The in-memory infrastructure bundle: a migrated in-memory [`Pool`] +
//! [`Repositories`], a memory-backed [`Storage`], and a [`BroadcastEventBus`].
//! One [`TestInfra::new`] call collapses the copy-pasted preamble that every
//! `falcon-api/tests/*` file used to repeat.

use std::sync::Arc;

use falcon_core::{BroadcastEventBus, CameraId, EventBus};
use falcon_db::{Camera, Pool, Repositories};
use falcon_storage::{ChunkStore, OpendalStorage, Spool, Storage};

use crate::camera::camera_row;

/// A full in-memory backend for integration tests.
#[derive(Clone)]
pub struct TestInfra {
    /// The migrated in-memory SQLite pool the repositories share.
    pub pool: Pool,
    /// Repository bundle over [`pool`](Self::pool).
    pub repos: Repositories,
    /// Memory-backed object storage.
    pub storage: Arc<dyn Storage>,
    /// The chunk store over [`storage`](Self::storage), spooling in memory:
    /// what the recorder writes and HLS reads.
    pub media: Arc<ChunkStore>,
    /// Process-internal broadcast event bus.
    pub bus: Arc<dyn EventBus>,
}

impl std::fmt::Debug for TestInfra {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestInfra").finish_non_exhaustive()
    }
}

impl TestInfra {
    /// Build a migrated in-memory DB, a memory storage backend, and a broadcast
    /// bus with the given `bus_capacity`.
    ///
    /// # Errors
    /// Returns an error if the in-memory pool or storage backend fail to
    /// initialise.
    pub async fn with_capacity(bus_capacity: usize) -> Result<Self, InfraError> {
        let pool = Pool::connect_in_memory_for_tests()
            .await
            .map_err(|e| InfraError(e.to_string()))?;
        let repos = Repositories::from_pool(pool.clone());
        let storage: Arc<dyn Storage> =
            Arc::new(OpendalStorage::memory().map_err(|e| InfraError(e.to_string()))?);
        let media = Arc::new(ChunkStore::new(storage.clone(), Spool::memory()));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(bus_capacity));
        Ok(Self {
            pool,
            repos,
            storage,
            media,
            bus,
        })
    }

    /// [`with_capacity`](Self::with_capacity) with a default bus capacity of 64.
    ///
    /// # Errors
    /// See [`with_capacity`](Self::with_capacity).
    pub async fn new() -> Result<Self, InfraError> {
        Self::with_capacity(64).await
    }

    /// Insert a healthy camera row and return its id.
    ///
    /// # Errors
    /// Returns an error if the insert fails.
    pub async fn insert_camera(&self, name: &str) -> Result<CameraId, InfraError> {
        let id = CameraId::new();
        self.insert_camera_row(&camera_row(id, name)).await?;
        Ok(id)
    }

    /// Insert a caller-built [`Camera`] row.
    ///
    /// # Errors
    /// Returns an error if the insert fails.
    pub async fn insert_camera_row(&self, camera: &Camera) -> Result<(), InfraError> {
        self.repos
            .cameras
            .create(camera)
            .await
            .map_err(|e| InfraError(e.to_string()))
    }
}

/// Opaque error from building or seeding [`TestInfra`].
#[derive(Debug, Clone)]
pub struct InfraError(String);

impl std::fmt::Display for InfraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InfraError {}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use falcon_storage::{ContentType, StorageKey};

    #[tokio::test]
    async fn bundle_wires_a_working_db_storage_and_bus() {
        let infra = TestInfra::new().await.unwrap();

        // DB round-trips a camera.
        let id = infra.insert_camera("front").await.unwrap();
        let cams = infra.repos.cameras.list(10, 0).await.unwrap();
        assert!(cams.iter().any(|c| c.id == id));

        // Storage round-trips bytes.
        let key = StorageKey::new("cameras/x/seg-0.m4s").unwrap();
        infra
            .storage
            .put(
                &key,
                bytes::Bytes::from_static(b"abc"),
                ContentType::video_fragmented_mp4(),
            )
            .await
            .unwrap();
        assert_eq!(&infra.storage.get(&key).await.unwrap()[..], b"abc");

        // Bus accepts a subscriber.
        let _rx = infra.bus.subscribe();
    }
}
