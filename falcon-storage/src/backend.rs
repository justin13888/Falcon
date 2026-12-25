//! Concrete [`Storage`] implementations backed by `opendal`.

mod build;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use jiff::Timestamp;
use opendal::Operator;
use tokio::io::AsyncReadExt as _;
use tracing::instrument;

use crate::error::{BackendError, StorageError};
use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

/// Bytes per write when [`Storage::put_file`] streams a file: above S3's
/// 5 MiB multipart minimum, and the most a chunk upload holds in memory.
pub(crate) const UPLOAD_PART: usize = 8 * 1024 * 1024;

/// Generic opendal-backed storage. The `name` is used in metrics + error
/// messages; backend-specific constructors below set it to a stable label
/// like `fs`, `s3`, `memory`.
#[derive(Clone)]
pub struct OpendalStorage {
    name: String,
    op: Operator,
    /// Set on durable filesystem backends
    /// ([`filesystem_durable`](Self::filesystem_durable)): after
    /// `writer.close()`, `put` fsyncs the written file and its parent
    /// directory rooted here. opendal 0.50's fs service exposes no fsync
    /// capability, so durability is done directly on the final path (no
    /// `atomic_write_dir` is configured — see storage/backends.md).
    fsync_root: Option<PathBuf>,
}

impl OpendalStorage {
    fn map_err(&self, err: opendal::Error) -> StorageError {
        // Callers that need `NotFound` semantics (`get`, `head`) match on the
        // opendal error kind themselves before delegating here, so every error
        // reaching this helper is a generic backend failure.
        StorageError::Backend {
            backend: self.name.clone(),
            source: BackendError::OpenDal(err),
        }
    }

    /// `map_err` for the write path, additionally classifying ENOSPC/EROFS
    /// into `falcon_storage_media_condition_total{backend, condition}` with a
    /// loud log line. Every storage composition (encrypted, redundant, bare)
    /// bottoms out in this backend's `put`, so classification lives in exactly
    /// one place ([storage/interface](../../docs/storage/interface.md)).
    fn map_put_err(&self, err: opendal::Error) -> StorageError {
        let mapped = self.map_err(err);
        if let Some(condition) = mapped.media_condition() {
            tracing::warn!(
                backend = %self.name,
                condition = condition.as_str(),
                "storage medium condition on write"
            );
            metrics::counter!(
                "falcon_storage_media_condition_total",
                "backend" => self.name.clone(),
                "condition" => condition.as_str()
            )
            .increment(1);
        }
        mapped
    }
}

impl OpendalStorage {
    /// Durability step for filesystem writes (`fsync_root` set): `sync_all`
    /// the written file, then its parent directory so the *dirent* is
    /// persisted too — without the directory sync a power loss can leave a
    /// fully-synced file unreachable. Runs on `spawn_blocking` (fsync on a
    /// dying disk is exactly when blocking stalls happen). Errors flow
    /// through the media-condition classifier like any other write error.
    async fn fsync_object(&self, root: PathBuf, key: &StorageKey) -> Result<(), StorageError> {
        let path = root.join(key.as_str());
        let backend = self.name.clone();
        let started = std::time::Instant::now();
        let result = tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            std::fs::File::open(&path)?.sync_all()?;
            if let Some(parent) = path.parent() {
                std::fs::File::open(parent)?.sync_all()?;
            }
            Ok(())
        })
        .await;
        metrics::histogram!("falcon_storage_fsync_seconds", "backend" => backend)
            .record(started.elapsed().as_secs_f64());
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(io)) => {
                let mapped = StorageError::Backend {
                    backend: self.name.clone(),
                    source: BackendError::Io(io),
                };
                if let Some(condition) = mapped.media_condition() {
                    tracing::warn!(backend = %self.name, condition = condition.as_str(),
                        "storage medium condition on fsync");
                    metrics::counter!("falcon_storage_media_condition_total",
                        "backend" => self.name.clone(), "condition" => condition.as_str())
                    .increment(1);
                }
                Err(mapped)
            }
            Err(join) => Err(StorageError::Backend {
                backend: self.name.clone(),
                source: BackendError::Io(std::io::Error::other(format!(
                    "fsync task failed: {join}"
                ))),
            }),
        }
    }
}

/// opendal's timestamp, which wraps jiff 0.2's, as a jiff 1 [`Timestamp`].
/// Both releases share one range, so `None` is unreachable in practice;
/// an out-of-range value reads as an unknown modification time.
fn to_timestamp(t: opendal::raw::Timestamp) -> Option<Timestamp> {
    let t = t.into_inner();
    Timestamp::new(t.as_second(), t.subsec_nanosecond()).ok()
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
            .map_err(|e| self.map_put_err(e))?;
        writer.write(body).await.map_err(|e| self.map_put_err(e))?;
        writer.close().await.map_err(|e| self.map_put_err(e))?;
        if let Some(root) = &self.fsync_root {
            self.fsync_object(root.clone(), key).await?;
        }
        Ok(())
    }

    /// Streams the file through opendal's writer 8 MiB (`UPLOAD_PART`) at a
    /// time (an S3 multipart part, a filesystem write), so a sealed chunk
    /// costs one part of memory rather than its whole size.
    #[instrument(skip(self, path), fields(backend = %self.name, key = %key))]
    async fn put_file(
        &self,
        key: &StorageKey,
        path: &Path,
        content_type: ContentType,
    ) -> Result<u64, StorageError> {
        let io_err = |source: std::io::Error| StorageError::Backend {
            backend: self.name.clone(),
            source: BackendError::Io(source),
        };
        let mut file = tokio::fs::File::open(path).await.map_err(io_err)?;
        let mut writer = self
            .op
            .writer_with(key.as_str())
            .content_type(content_type.as_str())
            .await
            .map_err(|e| self.map_put_err(e))?;
        let mut size = 0u64;
        loop {
            let mut part = bytes::BytesMut::with_capacity(UPLOAD_PART);
            while part.len() < UPLOAD_PART {
                if file.read_buf(&mut part).await.map_err(io_err)? == 0 {
                    break;
                }
            }
            if part.is_empty() {
                break;
            }
            size += part.len() as u64;
            let last = part.len() < UPLOAD_PART;
            if let Err(e) = writer.write(part.freeze()).await {
                let _ = writer.abort().await;
                return Err(self.map_put_err(e));
            }
            if last {
                break;
            }
        }
        writer.close().await.map_err(|e| self.map_put_err(e))?;
        if let Some(root) = &self.fsync_root {
            self.fsync_object(root.clone(), key).await?;
        }
        Ok(size)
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

    /// A native ranged read: S3 sends a `Range` header and the filesystem
    /// seeks, so a fragment costs its own bytes rather than its chunk's.
    #[instrument(skip(self), fields(backend = %self.name, key = %key, offset, len))]
    async fn get_range(
        &self,
        key: &StorageKey,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        let out_of_bounds = |size: u64| StorageError::RangeOutOfBounds {
            key: key.as_str().to_string(),
            offset,
            len,
            size,
        };
        let end = offset.checked_add(len).ok_or_else(|| out_of_bounds(0))?;
        if len == 0 {
            // opendal reads an empty range as "to the end"; answer it here,
            // still refusing an offset past the end of the object.
            return match self.head(key).await? {
                Some(meta) if offset <= meta.size => Ok(Bytes::new()),
                Some(meta) => Err(out_of_bounds(meta.size)),
                None => Err(StorageError::NotFound {
                    key: key.as_str().to_string(),
                }),
            };
        }
        match self.op.read_with(key.as_str()).range(offset..end).await {
            Ok(buf) if buf.len() as u64 == len => Ok(buf.to_bytes()),
            // A service may answer a range that overhangs the end with the
            // bytes it has; the index asked for more than exists.
            Ok(_) => {
                let size = self.head(key).await?.map_or(0, |m| m.size);
                Err(out_of_bounds(size))
            }
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Err(StorageError::NotFound {
                key: key.as_str().to_string(),
            }),
            Err(e) if e.kind() == opendal::ErrorKind::RangeNotSatisfied => {
                let size = self.head(key).await?.map_or(0, |m| m.size);
                Err(out_of_bounds(size))
            }
            // opendal checks a ranged read's length itself and fails a short
            // one as `Unexpected` ("reader got too little data"): S3 answers
            // an overhanging range with the bytes it has. Only the object's
            // size tells that apart from a transport failure.
            Err(e) => match self.head(key).await {
                Ok(Some(meta)) if end > meta.size => Err(out_of_bounds(meta.size)),
                _ => Err(self.map_err(e)),
            },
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
                last_modified: meta.last_modified().and_then(to_timestamp),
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
        // opendal 0.51 removed `metakey`: a lister now returns only what the
        // listing response carries. The fs and s3 listers fill in the
        // content length and last-modified time; an entry whose mode is
        // unknown (the memory lister's) carries neither, so it is stat'ed
        // below. No lister reports a content type, so list results leave it
        // `None` unless that stat supplies one. `recursive(true)` gives S3-style prefix
        // semantics on every service: all objects *under* the prefix are
        // yielded, however deep (the fs lister is otherwise
        // immediate-children only) — the orphan sweep walks `cameras/`
        // ([stream/retention]) and relies on this.
        let entries = self
            .op
            .lister_with(&prefix)
            .recursive(true)
            .await
            .map_err(|e| self.map_err(e))?;
        let mut out = Vec::new();
        use futures::stream::TryStreamExt as _;
        let mut stream = entries;
        while let Some(entry) = stream.try_next().await.map_err(|e| self.map_err(e))? {
            let p = entry.path().to_string();
            if let Some(after) = after.as_deref()
                && p.as_str() <= after
            {
                continue;
            }
            // Skip "directories" -- opendal exposes them as entries ending in '/'.
            if p.ends_with('/') {
                continue;
            }
            let key = match StorageKey::new(p.clone()) {
                Ok(k) => k,
                Err(_) => continue,
            };
            let meta = if entry.metadata().mode() == opendal::EntryMode::Unknown {
                match self.op.stat(&p).await {
                    Ok(meta) => meta,
                    // Deleted between the listing and the stat: it is no
                    // longer under the prefix.
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => continue,
                    Err(e) => return Err(self.map_err(e)),
                }
            } else {
                entry.metadata().clone()
            };
            out.push(ObjectMetadata {
                key,
                size: meta.content_length(),
                last_modified: meta.last_modified().and_then(to_timestamp),
                content_type: meta.content_type().map(str::to_string),
            });
        }
        // Drain-then-sort-then-truncate: the lister is drained completely
        // above (opendal does not guarantee a cross-service entry order, e.g.
        // the fs lister yields directory-iteration order), so we must sort the
        // full survivor set before truncating to `limit`. Truncating first
        // would return an arbitrary subset, breaking cross-page ordering.
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out.truncate(limit);
        Ok(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
