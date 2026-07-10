//! Backend-agnostic [`Storage`] trait + types.

use std::fmt;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;

/// Identifier for an object in a [`Storage`] backend.
///
/// Keys are forward-slash separated. They must NOT start with `/` and must
/// not contain `..` segments — both are rejected at construction so a buggy
/// caller can't traverse out of the backend root.
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StorageKey(String);

impl StorageKey {
    /// Build a key from an arbitrary string. Rejects keys that contain `..`,
    /// leading `/`, or NUL bytes.
    pub fn new(s: impl Into<String>) -> Result<Self, StorageError> {
        let s = s.into();
        if s.is_empty() {
            return Err(StorageError::InvalidKey {
                key: s,
                reason: "empty",
            });
        }
        if s.starts_with('/') {
            return Err(StorageError::InvalidKey {
                key: s,
                reason: "absolute keys are not allowed",
            });
        }
        if s.contains("..") {
            return Err(StorageError::InvalidKey {
                key: s,
                reason: "key contains `..`",
            });
        }
        if s.bytes().any(|b| b == 0) {
            return Err(StorageError::InvalidKey {
                key: s,
                reason: "NUL byte in key",
            });
        }
        Ok(Self(s))
    }

    /// The raw key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume self and return the inner string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for StorageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl AsRef<str> for StorageKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for StorageKey {
    type Error = StorageError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<String> for StorageKey {
    type Error = StorageError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

/// Metadata for a stored object.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectMetadata {
    pub key: StorageKey,
    pub size: u64,
    pub last_modified: Option<DateTime<Utc>>,
    pub content_type: Option<String>,
}

/// One-shot media type tag attached on `put`. Storage backends may persist
/// it (S3 does; the filesystem backend does not). Owned so the trait
/// remains object-safe and auto-mockable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentType(pub String);

impl ContentType {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    #[must_use]
    pub fn video_mp4() -> Self {
        Self("video/mp4".to_string())
    }
    #[must_use]
    pub fn video_fragmented_mp4() -> Self {
        Self("video/iso.segment".to_string())
    }
    #[must_use]
    pub fn octet_stream() -> Self {
        Self("application/octet-stream".to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Backend-agnostic storage interface used by the recorder.
///
/// Implementors are expected to be cheap to clone (typically `Arc`-wrapped
/// internals) so the same handle can be shared between the recorder, the
/// retention sweeper, and the HLS server.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait Storage: Send + Sync + 'static {
    /// Stable name used in metrics labels and error messages.
    fn name(&self) -> &str;

    /// Upload an object. Backends MAY perform atomic temp-rename writes; the
    /// caller assumes that on `Ok(())` the object is durable.
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError>;

    /// Read an object in full.
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError>;

    /// Delete an object. Idempotent: deleting a non-existent key returns
    /// `Ok(())`.
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError>;

    /// Return metadata for a key or `None` if it does not exist.
    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError>;

    /// List objects under `prefix`, paginated by `after` (return values
    /// strictly greater than `after`). Results are **sorted ascending by key**
    /// (byte-lexicographic [`StorageKey`] order) and capped at `limit` entries.
    /// Because the ordering is total and stable, paging by passing the last
    /// returned key as the next call's `after` never overlaps or skips a key
    /// that existed for the whole traversal.
    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dangerous_keys() {
        assert!(StorageKey::new("").is_err());
        assert!(StorageKey::new("/abs").is_err());
        assert!(StorageKey::new("a/../b").is_err());
        assert!(StorageKey::new("a/\0/b").is_err());
    }

    #[test]
    fn accepts_normal_keys() {
        for ok in ["a", "a/b", "deeply/nested/path.txt", "cam-1/seg/00001.m4s"] {
            assert!(StorageKey::new(ok).is_ok(), "should accept {ok:?}");
        }
    }
}
