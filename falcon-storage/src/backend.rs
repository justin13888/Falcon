//! Concrete [`Storage`] implementations backed by `opendal`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::StorageBackendConfig;
use jiff::Timestamp;
use opendal::Operator;
use opendal::services::{Fs, Memory, S3};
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
        assert_eq!(&storage.get_range(&key, 1, 3).await.unwrap()[..], b"ell");
        assert_eq!(&storage.get_range(&key, 0, 5).await.unwrap()[..], b"hello");
        assert!(storage.get_range(&key, 5, 0).await.unwrap().is_empty());
        for (offset, len) in [(3, 3), (6, 0), (9, 1)] {
            let err = storage.get_range(&key, offset, len).await.unwrap_err();
            assert!(
                matches!(err, StorageError::RangeOutOfBounds { size: 5, .. }),
                "{offset}+{len}: {err:?}"
            );
        }
        let meta = storage.head(&key).await.unwrap().unwrap();
        assert_eq!(meta.size, 5);
        let list = storage.list("dir/".to_string(), None, 10).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key.as_str(), "dir/a.bin");
        // Every backend must report the length through `list`, not just
        // `head`: the memory lister carries no metadata of its own.
        assert_eq!(list[0].size, 5, "listed objects report their length");
        storage.delete(&key).await.unwrap();
        assert!(storage.head(&key).await.unwrap().is_none());
        let missing = storage.get(&key).await.unwrap_err();
        assert!(matches!(missing, StorageError::NotFound { .. }));
        let missing = storage.get_range(&key, 0, 1).await.unwrap_err();
        assert!(matches!(missing, StorageError::NotFound { .. }));
    }

    /// `put_file` streams a file over several parts (two whole parts and a
    /// short tail, and an exact multiple with no tail) and an empty file,
    /// and the object reads back byte for byte with its size returned.
    #[tokio::test]
    async fn put_file_streams_every_part() {
        let dir = tempfile::tempdir().unwrap();
        let fs_root = dir.path().join("fs");
        let backends = [
            OpendalStorage::memory().unwrap(),
            OpendalStorage::filesystem_durable(&fs_root).unwrap(),
        ];
        for (i, len) in [2 * UPLOAD_PART + 123, UPLOAD_PART, 0]
            .into_iter()
            .enumerate()
        {
            let body: Vec<u8> = (0..len).map(|n| (n % 251) as u8).collect();
            let path = dir.path().join(format!("spooled-{i}"));
            std::fs::write(&path, &body).unwrap();
            for storage in &backends {
                let key = StorageKey::new(format!("chunks/{i}.chunk")).unwrap();
                let size = storage
                    .put_file(&key, &path, ContentType::octet_stream())
                    .await
                    .unwrap();
                assert_eq!(size, len as u64, "{}: size of {len}", storage.name());
                assert!(
                    storage.get(&key).await.unwrap() == body,
                    "{}: {len} bytes round trip",
                    storage.name()
                );
            }
        }
        let missing = backends[0]
            .put_file(
                &StorageKey::new("chunks/missing.chunk").unwrap(),
                &dir.path().join("absent"),
                ContentType::octet_stream(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(missing, StorageError::Backend { .. }),
            "{missing:?}"
        );
    }

    #[tokio::test]
    async fn memory_round_trip() {
        let s = OpendalStorage::memory().unwrap();
        round_trip(&s).await;
        assert_eq!(s.name(), "memory");
    }

    /// opendal's `Fs` root is a `String`, so a non-UTF-8 root cannot be
    /// represented faithfully — a lossy conversion would make the write path
    /// and the durable variant's fsync path diverge. Both constructors must
    /// reject such roots loudly at construction (storage/backends.md).
    #[cfg(unix)]
    #[tokio::test]
    async fn non_utf8_root_is_rejected_at_construction() {
        use std::os::unix::ffi::OsStrExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp
            .path()
            .join(std::ffi::OsStr::from_bytes(b"seg\xFFments"));
        for result in [
            OpendalStorage::filesystem(&root),
            OpendalStorage::filesystem_durable(&root),
        ] {
            let err = result.unwrap_err();
            assert!(matches!(err, StorageError::Backend { .. }), "got {err:?}");
            assert!(
                err.to_string().contains("UTF-8"),
                "error should name the constraint, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn filesystem_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpendalStorage::filesystem(tmp.path()).unwrap();
        round_trip(&s).await;
    }

    /// Insert keys in non-lexicographic order, then page through the listing
    /// with a small `limit`. The concatenation of pages (each paged by the
    /// last returned key) must be the globally sorted, gap-free walk of all
    /// keys — proving drain-then-sort-then-truncate keeps cross-page ordering
    /// correct even when the backend's native lister order is not sorted.
    async fn paginated_walk_is_globally_sorted(storage: &dyn Storage) {
        // 9 keys under a common prefix, inserted in a deliberately jumbled
        // (non-lexicographic) order.
        let insert_order = [
            "walk/seg-00000005.m4s",
            "walk/seg-00000001.m4s",
            "walk/seg-00000008.m4s",
            "walk/seg-00000000.m4s",
            "walk/seg-00000003.m4s",
            "walk/seg-00000007.m4s",
            "walk/seg-00000002.m4s",
            "walk/seg-00000006.m4s",
            "walk/seg-00000004.m4s",
        ];
        for k in insert_order {
            let key = StorageKey::new(k).unwrap();
            storage
                .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
                .await
                .unwrap();
        }

        let mut sorted = insert_order.to_vec();
        sorted.sort_unstable();

        // Page with limit=3 → exactly 3 pages of 3 for 9 keys.
        let limit = 3;
        let mut after: Option<String> = None;
        let mut walked: Vec<String> = Vec::new();
        let mut pages = 0;
        loop {
            let page = storage
                .list("walk/".to_string(), after.clone(), limit)
                .await
                .unwrap();
            if page.is_empty() {
                break;
            }
            pages += 1;
            assert!(page.len() <= limit, "page exceeded limit: {}", page.len());
            // Each page is itself ascending.
            for w in page.windows(2) {
                assert!(w[0].key < w[1].key, "page not ascending");
            }
            after = Some(page.last().unwrap().key.as_str().to_string());
            for m in page {
                walked.push(m.key.into_string());
            }
        }

        assert_eq!(pages, 3, "expected 3 pages of 3 keys each");
        // Globally sorted and gap-free: the walk equals the fully sorted set.
        assert_eq!(walked, sorted, "paginated walk was not globally sorted");
    }

    #[tokio::test]
    async fn memory_paginated_walk_is_globally_sorted() {
        let s = OpendalStorage::memory().unwrap();
        paginated_walk_is_globally_sorted(&s).await;
    }

    #[tokio::test]
    async fn filesystem_paginated_walk_is_globally_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpendalStorage::filesystem(tmp.path()).unwrap();
        paginated_walk_is_globally_sorted(&s).await;
    }

    /// S50: the durable variant behaves identically at the API level (put /
    /// get / head / list / delete round-trip, nested keys included) while
    /// fsyncing behind the scenes.
    #[tokio::test]
    async fn durable_filesystem_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpendalStorage::filesystem_durable(tmp.path()).unwrap();
        round_trip(&s).await;
        // Deeply nested key: parent-dir sync must handle fresh directories.
        let key = StorageKey::new("cameras/cam-1/segments/recording-x/seg-00000001.m4s").unwrap();
        s.put(
            &key,
            Bytes::from_static(b"seg"),
            ContentType::octet_stream(),
        )
        .await
        .unwrap();
        assert_eq!(&s.get(&key).await.unwrap()[..], b"seg");
    }

    /// S50: `from_config` selects the durable fs variant only when asked, and
    /// non-filesystem backends ignore the flag.
    #[tokio::test]
    async fn from_config_fsync_flag_selects_variant() {
        let tmp = tempfile::tempdir().unwrap();
        let fs_cfg = falcon_core::StorageBackendConfig::Filesystem {
            root: tmp.path().to_path_buf(),
        };
        let resolver = |_: &str| None;

        let durable = OpendalStorage::from_config(&fs_cfg, &resolver, true).unwrap();
        assert!(durable.fsync_root.is_some());
        let plain = OpendalStorage::from_config(&fs_cfg, &resolver, false).unwrap();
        assert!(plain.fsync_root.is_none());

        let mem = OpendalStorage::from_config(
            &falcon_core::StorageBackendConfig::Memory,
            &resolver,
            true,
        )
        .unwrap();
        assert!(mem.fsync_root.is_none(), "memory ignores fsync_on_write");
    }
}
