//! A backend that writes and deletes only while its store is verified.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;

use super::StoreIdentity;
use crate::error::StorageError;
use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

/// One backend behind its [`StoreIdentity`]: `put` and `delete` fail unless
/// the store's last check found it to be this database's. Reads always pass,
/// since they change nothing.
#[derive(Debug, Clone)]
pub struct GuardedStorage(Arc<StoreIdentity>);

impl GuardedStorage {
    #[must_use]
    pub fn new(identity: Arc<StoreIdentity>) -> Self {
        Self(identity)
    }
}

#[async_trait]
impl Storage for GuardedStorage {
    fn name(&self) -> &str {
        self.0.backend().name()
    }

    async fn owe_replicas(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.0.backend().owe_replicas(key).await
    }

    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        self.0.permit()?;
        self.0.backend().put(key, body, content_type).await
    }

    async fn put_file(
        &self,
        key: &StorageKey,
        path: &Path,
        content_type: ContentType,
    ) -> Result<u64, StorageError> {
        self.0.permit()?;
        self.0.backend().put_file(key, path, content_type).await
    }

    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        self.0.backend().get(key).await
    }

    async fn get_range(
        &self,
        key: &StorageKey,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        self.0.backend().get_range(key, offset, len).await
    }

    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.0.permit()?;
        self.0.backend().delete(key).await
    }

    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        self.0.backend().head(key).await
    }

    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        self.0.backend().list(prefix, after, limit).await
    }
}
