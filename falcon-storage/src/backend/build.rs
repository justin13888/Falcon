//! Building the operator each configured backend needs.

use std::path::Path;

use falcon_core::StorageBackendConfig;
use opendal::Operator;
use opendal::services::{Fs, Memory, S3};

use super::OpendalStorage;
use crate::error::{BackendError, StorageError};

impl OpendalStorage {
    /// Filesystem-backed storage rooted at `root`. The directory is
    /// auto-created on first write. Writes are NOT fsynced — see
    /// [`filesystem_durable`](Self::filesystem_durable) for the production
    /// (`storage.fsync_on_write`) variant.
    ///
    /// The root must be valid UTF-8: opendal's `Fs` service takes its root as
    /// a `String`, so a non-UTF-8 root cannot be represented faithfully — a
    /// lossy conversion would silently write under a different directory than
    /// the durable variant's fsync path uses. Non-UTF-8 roots are rejected
    /// loudly here so both paths derive from the same canonical
    /// representation (storage/backends.md).
    pub fn filesystem(root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let root = root.as_ref();
        let Some(root_str) = root.to_str() else {
            return Err(StorageError::Backend {
                backend: "fs".into(),
                source: BackendError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "filesystem root {} is not valid UTF-8; \
                         opendal requires a UTF-8 root path",
                        root.display()
                    ),
                )),
            });
        };
        let builder = Fs::default().root(root_str);
        let op = Operator::new(builder)
            .map_err(BackendError::OpenDal)
            .map_err(|e| StorageError::Backend {
                backend: "fs".into(),
                source: e,
            })?;
        Ok(Self {
            name: format!("fs:{root_str}"),
            op,
            fsync_root: None,
        })
    }

    /// Filesystem-backed storage whose `put` fsyncs the file and its parent
    /// directory after close, so a completed write survives power loss
    /// (`storage.fsync_on_write`, storage/backends.md). Inherits
    /// [`filesystem`](Self::filesystem)'s UTF-8 root requirement, so the
    /// fsync path and opendal's write path always name the same directory.
    pub fn filesystem_durable(root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let mut this = Self::filesystem(root.as_ref())?;
        this.fsync_root = Some(root.as_ref().to_path_buf());
        Ok(this)
    }

    /// In-process memory storage. Intended for tests and the `dev-noauth`
    /// server run; data is lost when the process exits.
    pub fn memory() -> Result<Self, StorageError> {
        let op = Operator::new(Memory::default())
            .map_err(BackendError::OpenDal)
            .map_err(|e| StorageError::Backend {
                backend: "memory".into(),
                source: e,
            })?;
        Ok(Self {
            name: "memory".into(),
            op,
            fsync_root: None,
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
            })?;
        Ok(Self {
            name: format!("s3:{bucket}"),
            op,
            fsync_root: None,
        })
    }

    /// Build a backend from a [`StorageBackendConfig`]. The `secret_key`
    /// closure is invoked to resolve the S3 secret, so the caller controls
    /// where it comes from (env var, key vault, etc.). `fsync_on_write`
    /// selects the durable filesystem variant; memory/S3 ignore it (S3
    /// durability is the service's contract, memory has no medium).
    pub fn from_config(
        cfg: &StorageBackendConfig,
        secret_key_resolver: &dyn Fn(&str) -> Option<String>,
        fsync_on_write: bool,
    ) -> Result<Self, StorageError> {
        match cfg {
            StorageBackendConfig::Filesystem { root } if fsync_on_write => {
                Self::filesystem_durable(root)
            }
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
}
