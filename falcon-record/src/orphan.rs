//! Orphaned-object reconciliation sweep.
//!
//! An object no row references is garbage, never corruption: a chunk
//! retention deleted the row of but not the object, an init segment whose
//! recording row is gone, or an object written before a crash whose row a
//! power loss rolled back. This sweep walks the `cameras/` prefix on the
//! primary backend and deletes objects older than a grace window that no DB
//! row (chunk by storage key, init segment by recording id) still
//! references. A database restored from a backup knows none of the footage
//! recorded since, so no pass runs until the primary store is verified to
//! match it (adr/0061). One pass runs shortly after boot, then on a slow interval.

use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, RecordingId};
use falcon_db::{ChunkRepo, RecordingRepo};
use falcon_storage::{ObjectMetadata, Storage, StoreIdentities};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::RecordError;

/// The storage prefix the sweep reconciles.
const SWEEP_PREFIX: &str = "cameras/";
/// Listing page size per storage round-trip.
const LIST_PAGE: usize = 1000;
/// Delay before the initial post-boot pass, so startup I/O settles first.
const INITIAL_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct OrphanConfig {
    /// Objects younger than this are never considered orphans
    /// (`storage.orphan_grace`). Must comfortably exceed the put→row-insert
    /// window (milliseconds), so in-flight writes are never collected.
    pub grace: Duration,
    /// Interval between passes after the initial one
    /// (`storage.orphan_sweep_interval`).
    pub sweep_interval: Duration,
    /// Maximum deletions per pass (`storage.orphan_max_delete_per_sweep`).
    pub max_delete_per_sweep: u32,
}

pub struct OrphanSweeper {
    config: OrphanConfig,
    storage: Arc<dyn Storage>,
    chunks: Arc<dyn ChunkRepo>,
    recordings: Arc<dyn RecordingRepo>,
    identities: StoreIdentities,
}

impl std::fmt::Debug for OrphanSweeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrphanSweeper")
            .field("grace", &self.config.grace)
            .field("interval", &self.config.sweep_interval)
            .finish_non_exhaustive()
    }
}

impl OrphanSweeper {
    #[must_use]
    pub fn new(
        config: OrphanConfig,
        storage: Arc<dyn Storage>,
        chunks: Arc<dyn ChunkRepo>,
        recordings: Arc<dyn RecordingRepo>,
    ) -> Self {
        Self {
            config,
            storage,
            chunks,
            recordings,
            identities: StoreIdentities::default(),
        }
    }

    /// Name the stores behind the storage, checked before each pass.
    #[must_use]
    pub fn with_identities(mut self, identities: StoreIdentities) -> Self {
        self.identities = identities;
        self
    }

    /// Run until `cancel` fires: one pass after a short startup delay, then
    /// one per `sweep_interval`. Pass failures are logged and retried next
    /// tick — the grace window makes orphan collection non-urgent.
    #[instrument(skip_all)]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), RecordError> {
        info!(
            grace_secs = self.config.grace.as_secs(),
            interval_secs = self.config.sweep_interval.as_secs(),
            "orphan sweeper started"
        );
        tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            () = tokio::time::sleep(INITIAL_DELAY) => {}
        }
        loop {
            match self.sweep_once().await {
                Ok(deleted) if deleted > 0 => info!(deleted, "orphan sweep complete"),
                Ok(_) => debug!("orphan sweep complete (no orphans)"),
                Err(e) => {
                    counter!("falcon_orphan_sweep_failures_total").increment(1);
                    error!(error = %e, "orphan sweep failed; will retry next interval");
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                () = tokio::time::sleep(self.config.sweep_interval) => {}
            }
        }
    }

    /// One reconciliation pass. Public for tests.
    #[instrument(skip(self))]
    pub async fn sweep_once(&self) -> Result<usize, RecordError> {
        self.identities.verify_for_deletes().await?;
        let now = Timestamp::now();
        let grace = SignedDuration::try_from(self.config.grace)
            .unwrap_or_else(|_| jiff::SignedDuration::from_hours(1));
        let mut deleted = 0usize;
        let mut after: Option<String> = None;
        'pages: loop {
            let page = self
                .storage
                .list(SWEEP_PREFIX.to_string(), after.clone(), LIST_PAGE)
                .await?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|m| m.key.as_str().to_string());
            for meta in page {
                if deleted as u32 >= self.config.max_delete_per_sweep {
                    warn!(
                        deleted,
                        cap = self.config.max_delete_per_sweep,
                        "orphan sweep hit per-pass deletion cap; remainder next pass \
                         (storage.orphan_max_delete_per_sweep)"
                    );
                    break 'pages;
                }
                // Age check. Listings don't reliably carry `last_modified`
                // (backend-dependent), so fall back to a `head` stat; an
                // object whose age still can't be determined is skipped,
                // never deleted — conservative by design.
                let modified = match meta.last_modified {
                    Some(modified) => Some(modified),
                    None => self
                        .storage
                        .head(&meta.key)
                        .await?
                        .and_then(|m| m.last_modified),
                };
                let old_enough = modified.is_some_and(|m| now.duration_since(m) > grace);
                if !old_enough {
                    continue;
                }
                if self.is_referenced(&meta).await? {
                    continue;
                }
                self.storage.delete(&meta.key).await?;
                counter!("falcon_orphans_deleted_total").increment(1);
                let age = modified
                    .map(|m| now.duration_since(m).as_secs())
                    .unwrap_or_default();
                info!(key = %meta.key, age_seconds = age, "deleted orphaned object");
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Is this object still referenced by the database? Init segments are
    /// resolved through their recording row (`recording-{rid}` path
    /// component, migration 0004); everything else through the chunk row
    /// keyed by it (migration 0010). Unparseable keys are treated as
    /// referenced — the sweep only ever deletes what it positively
    /// identifies as ours.
    async fn is_referenced(&self, meta: &ObjectMetadata) -> Result<bool, RecordError> {
        let key = meta.key.as_str();
        if key.ends_with("/init.m4s") {
            let Some(rid) = recording_of_key(key) else {
                return Ok(true);
            };
            return Ok(self.recordings.get(rid).await?.is_some());
        }
        Ok(self.chunks.get(key).await?.is_some())
    }
}

/// The recording a storage key belongs to, from its `recording-{rid}` path
/// component. An init segment has no row but its recording's.
#[must_use]
pub fn recording_of_key(key: &str) -> Option<RecordingId> {
    key.split('/')
        .find_map(|part| part.strip_prefix("recording-"))
        .and_then(|rid| RecordingId::from_str(rid).ok())
}

/// The camera a footage key belongs to: the component after `cameras/`.
#[must_use]
pub fn camera_of_key(key: &str) -> Option<CameraId> {
    let (camera, _) = key.strip_prefix(SWEEP_PREFIX)?.split_once('/')?;
    CameraId::from_str(camera).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use bytes::Bytes;
    use falcon_db::{
        Chunk, ChunkState, Pool, RecordingStatus, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo,
    };
    use falcon_storage::{ContentType, OpendalStorage, StorageKey};

    use super::*;
    use crate::test_helpers::insert_camera;

    struct Fixture {
        sweeper: OrphanSweeper,
        storage: Arc<dyn Storage>,
        chunks: Arc<dyn ChunkRepo>,
        recordings: Arc<dyn RecordingRepo>,
        camera_id: CameraId,
        // Keeps the fs root alive for the fixture's lifetime.
        _tmp: tempfile::TempDir,
    }

    /// Filesystem-backed fixture: the sweep's age check needs real object
    /// mtimes, which the memory backend does not provide (objects without a
    /// `last_modified` are conservatively skipped — by design).
    async fn fixture(max_delete: u32) -> Fixture {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        insert_camera(&SqlxCameraRepo::new(pool.clone()), camera_id).await;
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::filesystem(tmp.path()).unwrap());
        let chunks: Arc<dyn ChunkRepo> = Arc::new(SqlxChunkRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool));
        let sweeper = OrphanSweeper::new(
            OrphanConfig {
                // Zero grace: freshly-written files are already "older" than
                // the window; the fresh-object test overrides with a long
                // grace to exercise the in-flight protection.
                grace: Duration::ZERO,
                sweep_interval: Duration::from_secs(3600),
                max_delete_per_sweep: max_delete,
            },
            storage.clone(),
            chunks.clone(),
            recordings.clone(),
        );
        Fixture {
            sweeper,
            storage,
            chunks,
            recordings,
            camera_id,
            _tmp: tmp,
        }
    }

    async fn put(storage: &dyn Storage, key: &str) -> StorageKey {
        let k = StorageKey::new(key).unwrap();
        storage
            .put(&k, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap();
        k
    }

    /// A row-less chunk object is deleted; a rowed one is kept; an init of a
    /// live recording is kept while a dead recording's init goes.
    #[tokio::test]
    async fn sweep_deletes_only_unreferenced_objects() {
        let f = fixture(100).await;
        let rid = f
            .recordings
            .start(f.camera_id, Timestamp::now())
            .await
            .unwrap()
            .id;

        // Referenced chunk: row exists.
        let rowed_key = format!(
            "cameras/{}/segments/recording-{rid}/chunk-00000000.chunk",
            f.camera_id
        );
        put(f.storage.as_ref(), &rowed_key).await;
        f.chunks
            .open(&Chunk {
                storage_key: rowed_key.clone(),
                recording_id: rid,
                camera_id: f.camera_id,
                started_at: Timestamp::now(),
                ended_at: Timestamp::now(),
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: falcon_db::ChunkTier::Pending,
            })
            .await
            .unwrap();
        f.chunks
            .seal(&rowed_key, Timestamp::now(), 1, true)
            .await
            .unwrap();

        // Orphan chunk: object without a row (its row deleted, the object
        // delete lost).
        let orphan_key = format!(
            "cameras/{}/segments/recording-{rid}/chunk-00000030.chunk",
            f.camera_id
        );
        put(f.storage.as_ref(), &orphan_key).await;

        // Init of the live recording: referenced through the recording row.
        let live_init = format!("cameras/{}/segments/recording-{rid}/init.m4s", f.camera_id);
        put(f.storage.as_ref(), &live_init).await;

        // Init referencing a recording id that has no row.
        let ghost = RecordingId::new();
        let dead_init = format!(
            "cameras/{}/segments/recording-{ghost}/init.m4s",
            f.camera_id
        );
        put(f.storage.as_ref(), &dead_init).await;

        let deleted = f.sweeper.sweep_once().await.unwrap();
        assert_eq!(deleted, 2, "orphan chunk + dead init");

        let head = |k: &str| {
            let storage = f.storage.clone();
            let k = StorageKey::new(k).unwrap();
            async move { storage.head(&k).await.unwrap().is_some() }
        };
        assert!(head(&rowed_key).await, "rowed chunk kept");
        assert!(head(&live_init).await, "live recording init kept");
        assert!(!head(&orphan_key).await, "orphan chunk deleted");
        assert!(!head(&dead_init).await, "dead init deleted");
    }

    /// Objects inside the grace window are never touched, even without a row —
    /// that is the in-flight-put window.
    #[tokio::test]
    async fn fresh_objects_survive_the_grace_window() {
        let mut f = fixture(100).await;
        f.sweeper.config.grace = Duration::from_secs(3600);
        let fresh = format!(
            "cameras/{}/segments/recording-{}/seg-00000000.m4s",
            f.camera_id,
            RecordingId::new()
        );
        put(f.storage.as_ref(), &fresh).await;
        let deleted = f.sweeper.sweep_once().await.unwrap();
        assert_eq!(deleted, 0);
        assert!(
            f.storage
                .head(&StorageKey::new(fresh).unwrap())
                .await
                .unwrap()
                .is_some()
        );
    }

    /// The per-pass cap bounds deletions across listing pages.
    #[tokio::test]
    async fn deletion_cap_bounds_a_pass() {
        let f = fixture(2).await;
        for i in 0..5 {
            put(
                f.storage.as_ref(),
                &format!(
                    "cameras/{}/segments/recording-{}/seg-0000000{i}.m4s",
                    f.camera_id,
                    RecordingId::new()
                ),
            )
            .await;
        }
        let deleted = f.sweeper.sweep_once().await.unwrap();
        assert_eq!(deleted, 2, "cap honored");
        // Next pass collects more.
        let deleted = f.sweeper.sweep_once().await.unwrap();
        assert_eq!(deleted, 2);
    }

    /// The readiness sentinel and other out-of-prefix objects are untouched,
    /// and a completed recording's rowed objects survive.
    #[tokio::test]
    async fn out_of_prefix_and_completed_recordings_survive() {
        let f = fixture(100).await;
        put(f.storage.as_ref(), "_falcon/readiness-probe").await;

        let rid = f
            .recordings
            .start(f.camera_id, Timestamp::now())
            .await
            .unwrap()
            .id;
        f.recordings
            .end(rid, Timestamp::now(), RecordingStatus::Completed)
            .await
            .unwrap();
        let init = format!("cameras/{}/segments/recording-{rid}/init.m4s", f.camera_id);
        put(f.storage.as_ref(), &init).await;

        let deleted = f.sweeper.sweep_once().await.unwrap();
        assert_eq!(deleted, 0);
        assert!(
            f.storage
                .head(&StorageKey::new("_falcon/readiness-probe").unwrap())
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            f.storage
                .head(&StorageKey::new(init).unwrap())
                .await
                .unwrap()
                .is_some()
        );
    }

    /// Issue #72: with a database restored from a backup, every newer
    /// recording looks like an orphan. No pass runs until the store is
    /// adopted.
    #[tokio::test]
    async fn no_pass_runs_on_a_store_the_database_does_not_match() {
        let mut f = fixture(100).await;
        let orphan = put(f.storage.as_ref(), "cameras/c/newer.chunk").await;
        let store = crate::test_helpers::foreign_store(&f.storage).await;
        let identities = StoreIdentities::new(vec![store.clone()]);
        f.sweeper = f.sweeper.with_identities(identities);

        assert!(matches!(
            f.sweeper.sweep_once().await,
            Err(RecordError::Storage(
                falcon_storage::StorageError::StoreRefused { .. }
            ))
        ));
        assert!(f.storage.head(&orphan).await.unwrap().is_some());

        store.adopt().await.unwrap();
        assert_eq!(f.sweeper.sweep_once().await.unwrap(), 1);
        assert!(f.storage.head(&orphan).await.unwrap().is_none());
    }
}
