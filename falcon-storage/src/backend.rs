//! Concrete [`Storage`] implementations backed by `opendal`.

use std::path::Path;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{TimeZone, Utc};
use falcon_core::StorageBackendConfig;
use opendal::Operator;
use opendal::services::{Fs, Memory, S3};
use tracing::instrument;

use crate::error::{BackendError, StorageError};
use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

/// Generic opendal-backed storage. The `name` is used in metrics + error
/// messages; backend-specific constructors below set it to a stable label
/// like `fs`, `s3`, `memory`.
#[derive(Clone)]
pub struct OpendalStorage {
    name: String,
    op: Operator,
}

impl OpendalStorage {
    /// Filesystem-backed storage rooted at `root`. The directory is
    /// auto-created on first write.
    pub fn filesystem(root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let root_str = root.as_ref().to_string_lossy().into_owned();
        let builder = Fs::default().root(&root_str);
        let op = Operator::new(builder)
            .map_err(BackendError::OpenDal)
            .map_err(|e| StorageError::Backend {
                backend: "fs".into(),
                source: e,
            })?
            .finish();
        Ok(Self {
            name: format!("fs:{root_str}"),
            op,
        })
    }

    /// In-process memory storage. Intended for tests and the `dev-noauth`
    /// server run; data is lost when the process exits.
    pub fn memory() -> Result<Self, StorageError> {
        let op = Operator::new(Memory::default())
            .map_err(BackendError::OpenDal)
            .map_err(|e| StorageError::Backend {
                backend: "memory".into(),
                source: e,
            })?
            .finish();
        Ok(Self {
            name: "memory".into(),
            op,
        })
    }

    /// S3-compatible storage. `secret_key` should be read from a key vault
    /// or env var by the caller -- never logged or persisted in config.
    pub fn s3(
        bucket: &str,
        region: &str,
        prefix: &str,
        endpoint: Option<&str>,
        access_key_id: Option<&str>,
        secret_key: Option<&str>,
    ) -> Result<Self, StorageError> {
        let mut builder = S3::default().bucket(bucket).region(region).root(prefix);
        if let Some(endpoint) = endpoint {
            builder = builder.endpoint(endpoint);
        }
        if let Some(key) = access_key_id {
            builder = builder.access_key_id(key);
        }
        if let Some(secret) = secret_key {
            builder = builder.secret_access_key(secret);
        }
        let op = Operator::new(builder)
            .map_err(BackendError::OpenDal)
            .map_err(|e| StorageError::Backend {
                backend: format!("s3:{bucket}"),
                source: e,
            })?
            .finish();
        Ok(Self {
            name: format!("s3:{bucket}"),
            op,
        })
    }

    /// Build a backend from a [`StorageBackendConfig`]. The `secret_key`
    /// closure is invoked to resolve the S3 secret, so the caller controls
    /// where it comes from (env var, key vault, etc.).
    pub fn from_config(
        cfg: &StorageBackendConfig,
        secret_key_resolver: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, StorageError> {
        match cfg {
            StorageBackendConfig::Filesystem { root } => Self::filesystem(root),
            StorageBackendConfig::Memory => Self::memory(),
            StorageBackendConfig::S3 {
                bucket,
                region,
                prefix,
                endpoint,
                access_key_id,
                secret_key_env,
            } => {
                let secret = secret_key_env.as_deref().and_then(secret_key_resolver);
                Self::s3(
                    bucket,
                    region,
                    prefix,
                    endpoint.as_ref().map(url::Url::as_str),
                    access_key_id.as_deref(),
                    secret.as_deref(),
                )
            }
        }
    }

    fn map_err(&self, err: opendal::Error) -> StorageError {
        if err.kind() == opendal::ErrorKind::NotFound {
            // Backends shouldn't be asked to format a key here; callers add it.
            return StorageError::Backend {
                backend: self.name.clone(),
                source: BackendError::OpenDal(err),
            };
        }
        StorageError::Backend {
            backend: self.name.clone(),
            source: BackendError::OpenDal(err),
        }
    }
}

impl std::fmt::Debug for OpendalStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpendalStorage")
            .field("name", &self.name)
            .finish()
    }
}

#[async_trait]
impl Storage for OpendalStorage {
    fn name(&self) -> &str {
        &self.name
    }

    #[instrument(skip(self, body), fields(backend = %self.name, key = %key))]
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        let mut writer = self
            .op
            .writer_with(key.as_str())
            .content_type(content_type.as_str())
            .await
            .map_err(|e| self.map_err(e))?;
        writer.write(body).await.map_err(|e| self.map_err(e))?;
        writer.close().await.map_err(|e| self.map_err(e))?;
        Ok(())
    }

    #[instrument(skip(self), fields(backend = %self.name, key = %key))]
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        match self.op.read(key.as_str()).await {
            Ok(buf) => Ok(buf.to_bytes()),
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Err(StorageError::NotFound {
                key: key.as_str().to_string(),
            }),
            Err(e) => Err(self.map_err(e)),
        }
    }

    #[instrument(skip(self), fields(backend = %self.name, key = %key))]
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.op
            .delete(key.as_str())
            .await
            .map_err(|e| self.map_err(e))
    }

    #[instrument(skip(self), fields(backend = %self.name, key = %key))]
    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        match self.op.stat(key.as_str()).await {
            Ok(meta) => Ok(Some(ObjectMetadata {
                key: key.clone(),
                size: meta.content_length(),
                last_modified: meta.last_modified().map(|t| {
                    let secs = t.timestamp();
                    let nsecs = t.timestamp_subsec_nanos();
                    Utc.timestamp_opt(secs, nsecs)
                        .single()
                        .unwrap_or_else(Utc::now)
                }),
                content_type: meta.content_type().map(str::to_string),
            })),
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.map_err(e)),
        }
    }

    #[instrument(skip(self), fields(backend = %self.name, prefix, limit))]
    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        // Listing alone doesn't always populate content_length; request it
        // explicitly via `metakey`.
        let entries = self
            .op
            .lister_with(&prefix)
            .metakey(
                opendal::Metakey::ContentLength
                    | opendal::Metakey::LastModified
                    | opendal::Metakey::ContentType,
            )
            .await
            .map_err(|e| self.map_err(e))?;
        let mut out = Vec::new();
        use futures::stream::TryStreamExt as _;
        let mut stream = entries;
        while let Some(entry) = stream.try_next().await.map_err(|e| self.map_err(e))? {
            let p = entry.path().to_string();
            if let Some(after) = after.as_deref() {
                if p.as_str() <= after {
                    continue;
                }
            }
            // Skip "directories" -- opendal exposes them as entries ending in '/'.
            if p.ends_with('/') {
                continue;
            }
            let key = match StorageKey::new(p.clone()) {
                Ok(k) => k,
                Err(_) => continue,
            };
            let meta = entry.metadata();
            out.push(ObjectMetadata {
                key,
                size: meta.content_length(),
                last_modified: meta.last_modified().map(|t| {
                    let secs = t.timestamp();
                    let nsecs = t.timestamp_subsec_nanos();
                    Utc.timestamp_opt(secs, nsecs)
                        .single()
                        .unwrap_or_else(Utc::now)
                }),
                content_type: meta.content_type().map(str::to_string),
            });
            if out.len() >= limit {
                break;
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use bytes::Bytes;

    use super::*;

    async fn round_trip(storage: &dyn Storage) {
        let key = StorageKey::new("dir/a.bin").unwrap();
        storage
            .put(
                &key,
                Bytes::from_static(b"hello"),
                ContentType::octet_stream(),
            )
            .await
            .unwrap();
        let got = storage.get(&key).await.unwrap();
        assert_eq!(&got[..], b"hello");
        let meta = storage.head(&key).await.unwrap().unwrap();
        assert_eq!(meta.size, 5);
        let list = storage.list("dir/".to_string(), None, 10).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key.as_str(), "dir/a.bin");
        storage.delete(&key).await.unwrap();
        assert!(storage.head(&key).await.unwrap().is_none());
        let missing = storage.get(&key).await.unwrap_err();
        assert!(matches!(missing, StorageError::NotFound { .. }));
    }

    #[tokio::test]
    async fn memory_round_trip() {
        let s = OpendalStorage::memory().unwrap();
        round_trip(&s).await;
        assert_eq!(s.name(), "memory");
    }

    #[tokio::test]
    async fn filesystem_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpendalStorage::filesystem(tmp.path()).unwrap();
        round_trip(&s).await;
    }
}
