//! [`Storage`] adapter that transparently encrypts on `put` and decrypts on
//! `get`, under the system's data key of the day (adr/0051). The object's
//! storage key is bound as associated data, so opening a payload requires
//! both the key and the original path: a renamed object fails to open.
//!
//! The whole object is one seal, so a ranged read opens all of it and slices
//! the plaintext (the [`Storage::get_range`] default). Chunks, which are read
//! one fragment at a time, are sealed per fragment by the chunk store
//! instead.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use tracing::instrument;

use crate::encryption::{Envelope, KeyScope};
use crate::error::StorageError;
use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

/// A whole object's associated data: its storage key.
pub(crate) fn object_aad(key: &StorageKey) -> Vec<u8> {
    let mut aad = b"object\0".to_vec();
    aad.extend_from_slice(key.as_str().as_bytes());
    aad
}

#[derive(Clone)]
pub struct EncryptedStorage {
    inner: Arc<dyn Storage>,
    envelope: Arc<Envelope>,
}

impl EncryptedStorage {
    pub fn new(inner: Arc<dyn Storage>, envelope: Arc<Envelope>) -> Self {
        Self { inner, envelope }
    }
}

impl std::fmt::Debug for EncryptedStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedStorage")
            .field("inner", &self.inner.name())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Storage for EncryptedStorage {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn owe_replicas(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.inner.owe_replicas(key).await
    }

    #[instrument(skip(self, body))]
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        let sealed = self
            .envelope
            .seal(KeyScope::System, &body, &object_aad(key))
            .await?;
        self.inner.put(key, Bytes::from(sealed), content_type).await
    }

    #[instrument(skip(self))]
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        let sealed = self.inner.get(key).await?;
        Ok(Bytes::from(
            self.envelope
                .open(KeyScope::System, &sealed, &object_aad(key))
                .await?,
        ))
    }

    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.inner.delete(key).await
    }

    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        // Note: `size` here is the sealed size; the recorder accounts for
        // that elsewhere (it logs sealed_size separately).
        self.inner.head(key).await
    }

    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        self.inner.list(prefix, after, limit).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::OpendalStorage;
    use crate::encryption::MemoryDekStore;
    use crate::key_vault::{KeyVault, SecretKey};

    struct StaticVault;
    #[async_trait]
    impl KeyVault for StaticVault {
        async fn current_key(&self) -> Result<SecretKey, crate::error::EncryptionError> {
            SecretKey::from_slice(&[1u8; 32])
        }
    }

    fn envelope() -> Arc<Envelope> {
        Arc::new(Envelope::new(
            Arc::new(StaticVault),
            Arc::new(MemoryDekStore::default()),
        ))
    }

    #[tokio::test]
    async fn put_seals_get_opens() {
        let inner: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let store = EncryptedStorage::new(inner.clone(), envelope());
        let key = StorageKey::new("camera-1/segment-1.m4s").unwrap();
        let plaintext = Bytes::from_static(b"the original video bytes");
        store
            .put(&key, plaintext.clone(), ContentType::video_fragmented_mp4())
            .await
            .unwrap();
        // Raw inner bytes should NOT match plaintext.
        let raw = inner.get(&key).await.unwrap();
        assert_ne!(raw, plaintext);
        // Get through the adapter recovers plaintext.
        let opened = store.get(&key).await.unwrap();
        assert_eq!(opened, plaintext);
        // A whole-object seal cannot be opened in part, so a ranged read
        // (the trait's default) opens the object and slices the plaintext.
        let range = store.get_range(&key, 4, 8).await.unwrap();
        assert_eq!(&range[..], b"original");
    }

    #[tokio::test]
    async fn rename_breaks_authentication() {
        let inner: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let store = EncryptedStorage::new(inner.clone(), envelope());
        let key_a = StorageKey::new("camera-1/segment-1.m4s").unwrap();
        let key_b = StorageKey::new("camera-1/segment-2.m4s").unwrap();
        let plaintext = Bytes::from_static(b"v");
        store
            .put(
                &key_a,
                plaintext.clone(),
                ContentType::video_fragmented_mp4(),
            )
            .await
            .unwrap();
        let raw = inner.get(&key_a).await.unwrap();
        // Manually re-upload under a different key; opening should fail.
        inner
            .put(&key_b, raw, ContentType::video_fragmented_mp4())
            .await
            .unwrap();
        let err = store.get(&key_b).await.unwrap_err();
        assert!(matches!(err, StorageError::Encryption(_)));
    }
}
