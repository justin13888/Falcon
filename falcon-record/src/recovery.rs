//! Chunk recovery, at boot and at runtime (adr/0036).
//!
//! A chunk is `open` while its recorder appends to it. One still open at
//! boot was left by a crash, and its spool entry, its uploaded object (if
//! the crash fell after the upload) and its fragment index may disagree.
//! Recovery keeps the fragments whose bytes survived whole, deletes the
//! index rows past them, and seals what is left; a chunk with nothing left
//! is deleted. Spool entries no open chunk names are dropped.
//!
//! Both compare the database with the store, so neither starts until every
//! store footage is read from is verified (adr/0061): an unmounted store
//! looks like one whose chunks were all lost.
//!
//! [`recover_open_chunks`] runs once, before any camera starts, so no
//! recorder is appending to the chunks it reconciles.
//! [`retry_unowned_chunks`] runs the same reconciliation periodically for
//! chunks whose seal failed at runtime, skipping every chunk a writer
//! claims ([`ChunkStore::claim`]).
//!
//! Replicas sharing a database each spool their own chunks (adr/0075), so
//! neither touches one whose writer is running elsewhere. One whose writer
//! is gone is reconciled with what this process can read. Where its spool
//! entry is, that settles it, even when it is empty: a chunk has its entry
//! before its row (adr/0091). Elsewhere nothing found says nothing, and the
//! chunk is deleted only once its writer is not expected back
//! ([`WRITER_GRACE`]).
//!
//! The recordings a crash left active are ended after either
//! ([`fail_abandoned_recordings`], adr/0092).

mod recordings;

use falcon_db::{ChunkRepo, ChunkWriter, OpenChunk, RecordingRepo, SegmentRepo};
use falcon_storage::{ChunkStore, FragmentRange, RecoverySource, StorageKey};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, gauge};
use tracing::{info, instrument, warn};

use crate::chunk_index::seal_indexed;
use crate::error::RecordError;

pub use recordings::fail_abandoned_recordings;

/// Open chunks fetched per page. Recovery deletes or seals every chunk it
/// fetches, so each page is a fresh one.
const PAGE: u32 = 100;

/// How long after it was opened the chunk of a replica that is gone is kept
/// while nothing of it can be found. A container that restarts keeps its
/// spool and seals the chunk itself; a node may take hours to come back.
const WRITER_GRACE: SignedDuration = SignedDuration::from_hours(24);

/// What one recovery pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Open chunks found and sealed with at least one fragment.
    pub sealed: u64,
    /// Open chunks with nothing left, deleted.
    pub deleted: u64,
    /// Index rows dropped because their bytes did not survive.
    pub fragments_dropped: u64,
    /// Spool entries no open chunk named, dropped.
    pub spool_discarded: u64,
}

/// Reconcile every chunk a crash left open, then drop abandoned spool
/// entries. A chunk that fails to recover is logged and left open for the
/// runtime sweep ([`retry_unowned_chunks`]) and the next boot; recovery goes
/// on with the others.
///
/// Runs before any writer starts, so no chunk is claimed and every spool
/// entry no open chunk names is abandoned.
///
/// # Errors
///
/// When a store footage is read from is not verified, before anything is
/// changed, or when the database or the spool fails.
#[instrument(skip_all)]
pub async fn recover_open_chunks(
    media: &ChunkStore,
    chunks: &dyn ChunkRepo,
    segments: &dyn SegmentRepo,
    recordings: &dyn RecordingRepo,
) -> Result<RecoveryReport, RecordError> {
    // Checked here too, for the spool entries: a database restored from a
    // backup does not name the chunks opened since.
    media.identities().verify_for_recovery().await?;
    let mut report = reconcile_unowned(media, chunks, segments, recordings).await?;

    let open: std::collections::HashSet<String> = chunks
        .list_open(u32::MAX)
        .await?
        .into_iter()
        .map(|open| open.chunk.storage_key)
        .collect();
    for key in media.spooled().await? {
        if !open.contains(key.as_str()) {
            media.discard_spooled(&key).await?;
            report.spool_discarded += 1;
        }
    }

    if report != RecoveryReport::default() {
        info!(
            sealed = report.sealed,
            deleted = report.deleted,
            fragments_dropped = report.fragments_dropped,
            spool_discarded = report.spool_discarded,
            "recovered chunks left open by a crash"
        );
    }
    Ok(report)
}

/// Seal the open chunks no writer in this process claims: those whose seal
/// failed at runtime (a backend or S3 outage) or whose writer died. Each is
/// reconciled exactly as boot recovery does, so the bytes the spool holds
/// reach the backend once it is back, and retention and disk-pressure
/// eviction (which act on sealed chunks) reach them. A chunk that still
/// fails stays open for the next pass. Spool entries are left alone: a
/// writer creates its row and its entry while this runs.
///
/// Claims are per process; another process's chunks are told by the writer
/// the repository names ([`ChunkWriter`]).
///
/// # Errors
///
/// When there is a chunk to reconcile and a store footage is read from is
/// not verified, before anything is changed, or when the database fails.
#[instrument(skip_all)]
pub async fn retry_unowned_chunks(
    media: &ChunkStore,
    chunks: &dyn ChunkRepo,
    segments: &dyn SegmentRepo,
    recordings: &dyn RecordingRepo,
) -> Result<RecoveryReport, RecordError> {
    let report = reconcile_unowned(media, chunks, segments, recordings).await?;
    if report != RecoveryReport::default() {
        info!(
            sealed = report.sealed,
            deleted = report.deleted,
            fragments_dropped = report.fragments_dropped,
            "sealed chunks no writer held"
        );
    }
    Ok(report)
}

/// Reconcile every open chunk no writer claims, page by page. A chunk that
/// fails is counted in `falcon_chunks_unsealed` and skipped for the rest of
/// the pass.
async fn reconcile_unowned(
    media: &ChunkStore,
    chunks: &dyn ChunkRepo,
    segments: &dyn SegmentRepo,
    recordings: &dyn RecordingRepo,
) -> Result<RecoveryReport, RecordError> {
    let mut report = RecoveryReport::default();
    let mut skipped = std::collections::HashSet::new();
    let mut failed = 0u64;
    let mut verified = false;
    loop {
        let limit = PAGE.saturating_add(u32::try_from(skipped.len()).unwrap_or(u32::MAX));
        let page = chunks.list_open(limit).await?;
        let pending: Vec<_> = page
            .into_iter()
            .filter(|open| !skipped.contains(&open.chunk.storage_key))
            .collect();
        if pending.is_empty() {
            break;
        }
        for open in pending {
            let key = open.chunk.storage_key.clone();
            if open.writer == ChunkWriter::Running || media.is_claimed(&key) {
                skipped.insert(key);
                continue;
            }
            if !verified {
                media.identities().verify_for_recovery().await?;
                verified = true;
            }
            match recover_one(media, chunks, segments, &open, &mut report).await {
                Ok(Settled::Done) => {
                    // One already ended as failed may have lost segments
                    // since; one still active is ended after this pass.
                    let recording = open.chunk.recording_id;
                    if let Err(e) = recordings.settle_end(recording).await {
                        warn!(recording_id = %recording, error = %e,
                            "could not correct the end of a recording that failed");
                    }
                }
                Ok(Settled::Awaited) => {
                    skipped.insert(key);
                }
                Err(e) => {
                    counter!("falcon_recovery_chunk_failures_total").increment(1);
                    warn!(%key, error = %e,
                        "chunk recovery failed; it stays open for the next pass");
                    failed += 1;
                    skipped.insert(key);
                }
            }
        }
    }
    #[allow(clippy::cast_precision_loss)]
    gauge!("falcon_chunks_unsealed").set(failed as f64);
    Ok(report)
}

/// Where recovering a chunk ended.
enum Settled {
    /// It is sealed or deleted.
    Done,
    /// Its spool entry is at a replica that may come back, or that lost its
    /// lease and still writes; left as it is.
    Awaited,
}

async fn recover_one(
    media: &ChunkStore,
    chunks: &dyn ChunkRepo,
    segments: &dyn SegmentRepo,
    open: &OpenChunk,
    report: &mut RecoveryReport,
) -> Result<Settled, RecordError> {
    let (key, camera) = (open.chunk.storage_key.as_str(), open.chunk.camera_id);
    let storage_key = StorageKey::new(key.to_string())?;
    let index = segments.list_for_chunk(key).await?;
    let ranges: Vec<FragmentRange> = index
        .iter()
        .map(|s| FragmentRange {
            offset: s.byte_offset,
            len: s.size_bytes,
        })
        .collect();
    let recovered = media.recover(&storage_key, camera, &ranges).await?;
    let age = Timestamp::now().duration_since(open.chunk.started_at);
    if open.writer == ChunkWriter::Gone
        && matches!(recovered.source, RecoverySource::Missing)
        && age < WRITER_GRACE
    {
        return Ok(Settled::Awaited);
    }

    if let Some(first_lost) = index.get(recovered.kept) {
        let dropped = segments
            .delete_for_chunk_from(key, first_lost.byte_offset)
            .await?;
        report.fragments_dropped += dropped;
        counter!("falcon_recovery_fragments_dropped_total").increment(dropped);
    }

    let Some(last) = recovered.kept.checked_sub(1).and_then(|i| index.get(i)) else {
        // Nothing survived: the chunk goes, with whatever bytes it has.
        chunks.delete(key).await?;
        media.delete(&storage_key).await?;
        report.deleted += 1;
        counter!("falcon_recovery_chunks_total", "outcome" => "deleted").increment(1);
        return Ok(Settled::Done);
    };

    let size = match recovered.source {
        RecoverySource::Spool => seal_indexed(media, chunks, &storage_key, camera).await?,
        RecoverySource::Stored => {
            // The crash may have come before the copy was recorded, or power
            // loss undone it. Once sealed, nothing would owe it again.
            media.storage().owe_replicas(&storage_key).await?;
            recovered.size
        }
        RecoverySource::Missing => recovered.size,
    };
    let ended_at = fragment_end(last.started_at, last.duration_seconds);
    // Whether its writer saw motion died with it: count it as motion, so
    // a motion-mode camera keeps footage it cannot judge (adr/0066).
    chunks.seal(key, ended_at, size, true).await?;
    report.sealed += 1;
    counter!("falcon_recovery_chunks_total", "outcome" => "sealed").increment(1);
    Ok(Settled::Done)
}

/// When a fragment of `duration_seconds` that starts at `started_at` ends.
pub(crate) fn fragment_end(started_at: Timestamp, duration_seconds: f64) -> Timestamp {
    SignedDuration::try_from_secs_f64(duration_seconds)
        .ok()
        .and_then(|d| started_at.checked_add(d).ok())
        .unwrap_or(started_at)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod recording_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;
    use falcon_core::{CameraId, RecordingId, SegmentId};
    use falcon_db::{
        Chunk, ChunkState, Pool, RecordingRepo, Segment, SqlxCameraRepo, SqlxChunkRepo,
        SqlxRecordingRepo, SqlxReplicationRepo, SqlxSegmentRepo,
    };
    use falcon_storage::{
        ContentType, OpendalStorage, RedundantStorage, ReplicaOutbox, Spool, Storage, StorageError,
    };

    use super::*;
    use crate::test_helpers::insert_camera;

    struct Fixture {
        pool: Pool,
        media: ChunkStore,
        backend: Arc<dyn Storage>,
        chunks: SqlxChunkRepo,
        segments: SqlxSegmentRepo,
        recordings: SqlxRecordingRepo,
        camera_id: CameraId,
        recording_id: RecordingId,
    }

    impl Fixture {
        async fn new() -> Self {
            Self::with_spool(Spool::memory()).await
        }

        async fn with_spool(spool: Spool) -> Self {
            let pool = Pool::connect_in_memory_for_tests().await.unwrap();
            let camera_id = CameraId::new();
            insert_camera(&SqlxCameraRepo::new(pool.clone()), camera_id).await;
            let recording_id = SqlxRecordingRepo::new(pool.clone())
                .start(camera_id, Timestamp::now())
                .await
                .unwrap()
                .id;
            let backend: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
            Self {
                media: ChunkStore::new(backend.clone(), spool),
                backend,
                chunks: SqlxChunkRepo::new(pool.clone()),
                segments: SqlxSegmentRepo::new(pool.clone()),
                recordings: SqlxRecordingRepo::new(pool.clone()),
                pool,
                camera_id,
                recording_id,
            }
        }

        /// Upload a chunk whose copy no replica is owed, as a crash between
        /// the upload and the outbox row leaves it, then put `outbox` in the
        /// way of every write.
        async fn uploaded_but_not_owed(&mut self, outbox: Arc<dyn ReplicaOutbox>) -> StorageKey {
            let key = self.open("uploaded").await;
            self.write(&key, 0, 1, 10).await;
            self.media.seal(&key).await.unwrap();
            let budget = std::time::Duration::from_secs(5);
            let stack = RedundantStorage::new(self.backend.clone(), vec![], budget);
            self.media = ChunkStore::new(Arc::new(stack.with_outbox(outbox)), Spool::memory());
            key
        }

        async fn recover(&self) -> RecoveryReport {
            recover_open_chunks(&self.media, &self.chunks, &self.segments, &self.recordings)
                .await
                .unwrap()
        }

        /// Open a chunk row and its spool entry.
        async fn open(&self, name: &str) -> StorageKey {
            let dir = format!("cameras/{}/recording-{}", self.camera_id, self.recording_id);
            let key = StorageKey::new(format!("{dir}/{name}.chunk")).unwrap();
            self.chunks
                .open(&Chunk {
                    storage_key: key.as_str().to_string(),
                    recording_id: self.recording_id,
                    camera_id: self.camera_id,
                    started_at: Timestamp::now(),
                    ended_at: Timestamp::now(),
                    size_bytes: 0,
                    state: ChunkState::Open,
                    motion: false,
                    tier: falcon_db::ChunkTier::Pending,
                })
                .await
                .unwrap();
            self.media.begin(&key).await.unwrap();
            key
        }

        /// Index fragment `sequence` of `key` at `range`.
        async fn index(&self, key: &StorageKey, sequence: u64, range: FragmentRange) -> Segment {
            let seg = Segment {
                id: SegmentId::new(),
                recording_id: self.recording_id,
                camera_id: self.camera_id,
                sequence,
                started_at: Timestamp::from_second(1_700_000_000 + 2 * sequence as i64).unwrap(),
                duration_seconds: 2.0,
                size_bytes: range.len,
                storage_key: key.as_str().to_string(),
                byte_offset: range.offset,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: true,
            };
            self.segments.insert(&seg).await.unwrap();
            seg
        }

        /// The sequences of the fragments the sealed chunk's own index
        /// names, which are those its rows do.
        async fn indexed(&self, key: &StorageKey) -> Vec<u64> {
            let chunk = self.chunks.get(key.as_str()).await.unwrap().unwrap();
            assert_eq!(chunk.state, ChunkState::Sealed);
            let size = chunk.size_bytes;
            let index = self.media.read_index(key, self.camera_id, size).await;
            let index = index.unwrap().unwrap();
            let footage = crate::footage_of_index(key, self.camera_id, size, &index).unwrap();
            let rows = self.segments.list_for_chunk(key.as_str()).await.unwrap();
            assert_eq!(footage.segments, rows);
            rows.iter().map(|row| row.sequence).collect()
        }

        /// Append and index a fragment of `len` bytes of `byte`.
        async fn write(&self, key: &StorageKey, sequence: u64, byte: u8, len: usize) -> Segment {
            let range = self
                .media
                .append(key, self.camera_id, Bytes::from(vec![byte; len]))
                .await
                .unwrap();
            self.index(key, sequence, range).await
        }
    }

    /// A crash that lost the spool's tail (it is never fsynced) after the
    /// index row naming it committed: the fragments that survived whole are
    /// kept and uploaded, the row past them is dropped, and the chunk ends
    /// sealed at the end of the last survivor.
    #[tokio::test]
    async fn a_lost_spool_tail_keeps_the_whole_fragments_and_seals() {
        let f = Fixture::new().await;
        let key = f.open("a").await;
        let first = f.write(&key, 0, 1, 100).await;
        let second = f.write(&key, 1, 2, 50).await;
        // Indexed, but its bytes never reached the spool.
        let lost = f
            .index(
                &key,
                2,
                FragmentRange {
                    offset: 150,
                    len: 70,
                },
            )
            .await;

        let report = f.recover().await;
        assert_eq!(
            report,
            RecoveryReport {
                sealed: 1,
                fragments_dropped: 1,
                ..RecoveryReport::default()
            }
        );
        let chunk = f.chunks.get(key.as_str()).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Sealed);
        assert_eq!(f.indexed(&key).await, [0, 1]);
        assert_eq!(
            chunk.ended_at,
            second.started_at + SignedDuration::from_secs(2),
            "the chunk ends where its last surviving fragment does"
        );
        let index = f.segments.list_for_chunk(key.as_str()).await.unwrap();
        assert_eq!(
            index.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![first.id, second.id]
        );
        assert!(f.segments.get(lost.id).await.unwrap().is_none());
        let stored = f.backend.get(&key).await.unwrap();
        assert_eq!(stored.len() as u64, chunk.size_bytes);
        assert_eq!(
            f.media
                .read_fragment(
                    &key,
                    f.camera_id,
                    FragmentRange {
                        offset: 100,
                        len: 50
                    }
                )
                .await
                .unwrap(),
            Bytes::from(vec![2u8; 50])
        );
        assert!(f.media.spooled().await.unwrap().is_empty());
    }

    /// A crash between a fragment's spool append and its index row: the
    /// unindexed bytes are cut, so the sealed chunk holds only what the
    /// index names.
    #[tokio::test]
    async fn unindexed_spool_bytes_are_cut_before_the_upload() {
        let f = Fixture::new().await;
        let key = f.open("b").await;
        f.write(&key, 0, 1, 64).await;
        f.media
            .append(&key, f.camera_id, Bytes::from(vec![9u8; 32]))
            .await
            .unwrap();

        let report = f.recover().await;
        assert_eq!(report.sealed, 1);
        assert_eq!(report.fragments_dropped, 0);
        let stored = f.backend.get(&key).await.unwrap();
        assert_eq!(&stored[..64], &[1u8; 64]);
        assert!(!stored.contains(&9), "the cut bytes are not uploaded");
        assert_eq!(f.indexed(&key).await, [0]);
    }

    /// A crash anywhere between a chunk's index being appended and its
    /// `sealed` mark: one torn or whole in the spool is cut off and written
    /// again, and one already uploaded with its chunk is kept, so a sealed
    /// chunk always ends with the index of the fragments it has (adr/0087).
    #[tokio::test]
    async fn a_crash_while_sealing_leaves_a_chunk_with_one_whole_index() {
        for (uploaded, torn) in [(false, false), (false, true), (true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let f = Fixture::with_spool(Spool::dir(dir.path())).await;
            let key = f.open("sealing").await;
            f.write(&key, 0, 1, 10).await;
            f.write(&key, 1, 2, 10).await;
            let chunks = &f.chunks;
            if uploaded {
                seal_indexed(&f.media, chunks, &key, f.camera_id)
                    .await
                    .unwrap();
            } else {
                let index = Bytes::from_static(b"one the crash left");
                f.media
                    .append_index(&key, f.camera_id, index)
                    .await
                    .unwrap();
                if torn {
                    let path = dir.path().join(falcon_storage::SPOOL_SUBDIR);
                    let path = path.join(key.as_str());
                    let spooled = std::fs::read(&path).unwrap();
                    std::fs::write(&path, &spooled[..spooled.len() - 5]).unwrap();
                }
            }

            let report = f.recover().await;
            assert_eq!((report.sealed, report.fragments_dropped), (1, 0));
            assert_eq!(f.indexed(&key).await, [0, 1]);
            let stored = f.backend.get(&key).await.unwrap();
            assert!(!stored.windows(5).any(|w| w == b"crash"));
        }
    }

    /// A crash after the upload and spool removal, before the `sealed`
    /// mark: the stored object is the chunk, and only the mark is missing.
    #[tokio::test]
    async fn an_uploaded_chunk_is_only_marked_sealed() {
        let f = Fixture::new().await;
        let key = f.open("c").await;
        f.write(&key, 0, 1, 10).await;
        f.write(&key, 1, 2, 10).await;
        assert_eq!(f.media.seal(&key).await.unwrap(), 20);

        let report = f.recover().await;
        assert_eq!(report.sealed, 1);
        let chunk = f.chunks.get(key.as_str()).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Sealed);
        assert_eq!(chunk.size_bytes, 20);
        assert_eq!(
            f.segments.list_for_chunk(key.as_str()).await.unwrap().len(),
            2
        );
    }

    /// Issue #30: neither the spool nor the outbox says the replicas lack
    /// an uploaded chunk, so recovery owes them the copy.
    #[tokio::test]
    async fn an_uploaded_chunk_is_owed_to_the_replicas() {
        use falcon_db::ReplicationRepo as _;

        let mut f = Fixture::new().await;
        let outbox = Arc::new(SqlxReplicationRepo::new(f.pool.clone()));
        let target = "fs:/offsite".to_string();
        outbox
            .set_targets(std::slice::from_ref(&target), Timestamp::now())
            .await
            .unwrap();
        let key = f
            .uploaded_but_not_owed(Arc::new(crate::DbOutbox::new(outbox.clone())))
            .await;
        assert_eq!(outbox.owed(&target, key.as_str()).await.unwrap(), None);

        assert_eq!(f.recover().await.sealed, 1);
        let copy = Some(falcon_db::ReplicationOp::Copy);
        assert_eq!(outbox.owed(&target, key.as_str()).await.unwrap(), copy);
    }

    struct FullOutbox;

    #[async_trait::async_trait]
    impl ReplicaOutbox for FullOutbox {
        async fn copy(&self, _key: &StorageKey) -> Result<(), StorageError> {
            Err(StorageError::Outbox("full".into()))
        }
        async fn delete(&self, _key: &StorageKey) -> Result<(), StorageError> {
            Err(StorageError::Outbox("full".into()))
        }
    }

    /// A chunk whose copy cannot be recorded stays open for the next pass:
    /// once sealed, nothing would look at it again.
    #[tokio::test]
    async fn an_uploaded_chunk_stays_open_until_its_copy_is_owed() {
        let mut f = Fixture::new().await;
        let key = f.uploaded_but_not_owed(Arc::new(FullOutbox)).await;
        assert_eq!(f.recover().await.sealed, 0);
        let chunk = f.chunks.get(key.as_str()).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Open);
    }

    /// A chunk opened just before the crash, with no fragment surviving,
    /// is deleted with its rows; one that lost everything likewise.
    #[tokio::test]
    async fn a_chunk_with_nothing_left_is_deleted() {
        let f = Fixture::new().await;
        let empty = f.open("d").await;
        let gone = f.open("e").await;
        let lost = f
            .index(&gone, 0, FragmentRange { offset: 0, len: 10 })
            .await;
        // Neither spool entry nor object survives for `gone`.
        f.media.discard_spooled(&gone).await.unwrap();

        let report = f.recover().await;
        assert_eq!(
            report,
            RecoveryReport {
                deleted: 2,
                fragments_dropped: 1,
                ..RecoveryReport::default()
            }
        );
        for key in [&empty, &gone] {
            assert!(f.chunks.get(key.as_str()).await.unwrap().is_none());
        }
        assert!(f.segments.get(lost.id).await.unwrap().is_none());
        assert!(f.media.spooled().await.unwrap().is_empty());
    }

    /// A spool entry no open chunk names is dropped without touching the
    /// sealed object of the same key; a sealed chunk is left alone.
    #[tokio::test]
    async fn abandoned_spool_entries_are_discarded() {
        let f = Fixture::new().await;
        let key = f.open("f").await;
        f.write(&key, 0, 1, 8).await;
        f.media.seal(&key).await.unwrap();
        f.chunks
            .seal(key.as_str(), Timestamp::now(), 8, true)
            .await
            .unwrap();
        // The seal's spool removal was lost: the entry reappears.
        f.media.begin(&key).await.unwrap();
        f.media
            .append(&key, f.camera_id, Bytes::from_static(b"stale"))
            .await
            .unwrap();
        // And one naming no chunk at all.
        let stray = StorageKey::new("c/stray.chunk").unwrap();
        f.media.begin(&stray).await.unwrap();

        let report = f.recover().await;
        assert_eq!(
            report,
            RecoveryReport {
                spool_discarded: 2,
                ..RecoveryReport::default()
            }
        );
        assert!(f.media.spooled().await.unwrap().is_empty());
        assert_eq!(
            f.backend.get(&key).await.unwrap(),
            Bytes::from(vec![1u8; 8])
        );
        assert_eq!(
            f.chunks.get(key.as_str()).await.unwrap().unwrap().state,
            ChunkState::Sealed
        );
        f.backend
            .put(&stray, Bytes::new(), ContentType::octet_stream())
            .await
            .unwrap();
        assert_eq!(f.recover().await, RecoveryReport::default());
    }

    /// A spool directory shared with the database, a filesystem storage
    /// root and the key file (a misconfiguration such as `spool_dir =
    /// "data"`): recovery drops only the stray entry the spool wrote, and
    /// every other file under the directory survives.
    #[tokio::test]
    async fn recovery_never_touches_files_the_spool_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let f = Fixture::with_spool(Spool::dir(dir.path())).await;
        let foreign = [
            "falcon.sqlite",
            "falcon.sqlite-wal",
            "master.key",
            "segments/cameras/c/segments/recording-r/chunk-00000000.chunk",
            "c/stray.chunk",
        ];
        for name in foreign {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"not the spool's").unwrap();
        }
        let stray = StorageKey::new("c/stray.chunk").unwrap();
        f.media.begin(&stray).await.unwrap();

        let report = f.recover().await;
        assert_eq!(
            report,
            RecoveryReport {
                spool_discarded: 1,
                ..RecoveryReport::default()
            }
        );
        for name in foreign {
            assert_eq!(
                std::fs::read(dir.path().join(name)).unwrap(),
                b"not the spool's",
                "{name} must survive recovery"
            );
        }
    }

    /// A backend that refuses every write while `down` is set: a storage or
    /// S3 outage.
    struct Outage {
        inner: OpendalStorage,
        down: std::sync::atomic::AtomicBool,
    }

    impl Outage {
        fn check(&self) -> Result<(), falcon_storage::StorageError> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                Err(falcon_storage::StorageError::Backend {
                    backend: "outage".into(),
                    source: falcon_storage::BackendError::Io(std::io::Error::other("down")),
                })
            } else {
                Ok(())
            }
        }
    }

    #[async_trait::async_trait]
    impl Storage for Outage {
        fn name(&self) -> &str {
            "outage"
        }
        async fn put(
            &self,
            key: &StorageKey,
            body: Bytes,
            content_type: ContentType,
        ) -> Result<(), falcon_storage::StorageError> {
            self.check()?;
            self.inner.put(key, body, content_type).await
        }
        async fn get(&self, key: &StorageKey) -> Result<Bytes, falcon_storage::StorageError> {
            self.inner.get(key).await
        }
        async fn delete(&self, key: &StorageKey) -> Result<(), falcon_storage::StorageError> {
            self.inner.delete(key).await
        }
        async fn head(
            &self,
            key: &StorageKey,
        ) -> Result<Option<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
            self.inner.head(key).await
        }
        async fn list(
            &self,
            prefix: String,
            after: Option<String>,
            limit: usize,
        ) -> Result<Vec<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
            self.inner.list(prefix, after, limit).await
        }
    }

    /// A seal that fails during an outage releases the writer's claim, and
    /// the runtime sweep seals the chunk once the backend is back: it is
    /// not left open in the spool until the next boot. A chunk a writer
    /// still claims, and a spool entry no row names, are left alone.
    #[tokio::test]
    async fn the_runtime_sweep_seals_a_chunk_whose_seal_failed() {
        let outage = Arc::new(Outage {
            inner: OpendalStorage::memory().unwrap(),
            down: std::sync::atomic::AtomicBool::new(false),
        });
        let mut f = Fixture::new().await;
        f.backend = outage.clone();
        f.media = ChunkStore::new(outage.clone(), Spool::memory());
        let media = Arc::new(f.media.clone());
        let writer = crate::chunking::ChunkWriter::new(
            f.camera_id,
            "c".into(),
            std::time::Duration::from_secs(60),
            media.clone(),
            Arc::new(f.chunks.clone()),
        );
        let appended = writer
            .append(
                f.recording_id,
                0,
                Timestamp::now(),
                std::time::Duration::from_secs(2),
                Bytes::from_static(b"fragment"),
                false,
            )
            .await
            .unwrap();
        let key = StorageKey::new(appended.key.clone()).unwrap();
        f.index(&key, 0, appended.range).await;
        assert!(media.is_claimed(key.as_str()), "the writer holds its chunk");

        // A chunk another writer still appends to, and a spool entry whose
        // row a writer is about to write.
        let live = f.open("live").await;
        let _live_claim = media.claim(&live);
        f.write(&live, 1, 3, 16).await;
        let starting = StorageKey::new("c/starting.chunk").unwrap();
        f.media.begin(&starting).await.unwrap();

        outage.down.store(true, std::sync::atomic::Ordering::SeqCst);
        writer.seal().await.unwrap_err();
        assert!(!media.is_claimed(key.as_str()), "a failed seal releases");
        let still_down = retry_unowned_chunks(&f.media, &f.chunks, &f.segments, &f.recordings)
            .await
            .unwrap();
        assert_eq!(still_down, RecoveryReport::default());
        assert_eq!(
            f.chunks.get(key.as_str()).await.unwrap().unwrap().state,
            ChunkState::Open,
            "a seal that fails again leaves the chunk open for the next pass"
        );

        outage
            .down
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let report = retry_unowned_chunks(&f.media, &f.chunks, &f.segments, &f.recordings)
            .await
            .unwrap();
        assert_eq!(
            report,
            RecoveryReport {
                sealed: 1,
                ..RecoveryReport::default()
            }
        );
        let chunk = f.chunks.get(key.as_str()).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Sealed);
        let stored = f.backend.get(&key).await.unwrap();
        assert!(stored.starts_with(b"fragment"));
        assert_eq!(f.indexed(&key).await, [0]);
        assert_eq!(
            f.chunks.get(live.as_str()).await.unwrap().unwrap().state,
            ChunkState::Open,
            "a claimed chunk is its writer's"
        );
        let spooled = f.media.spooled().await.unwrap();
        assert!(spooled.contains(&live) && spooled.contains(&starting));
    }

    /// Issue #46: beside other replicas, recovery leaves a running one's
    /// open chunk alone at boot and at runtime, waits for the bytes of one
    /// that is gone, and seals what it can read of either.
    #[tokio::test]
    async fn a_replica_recovers_only_what_no_other_is_writing() {
        use falcon_core::ReplicaId;
        use falcon_db::{CameraLeaseRepo as _, SqlxCameraLeaseRepo};

        let mut f = Fixture::new().await;
        let (peer, me) = (ReplicaId::new(), ReplicaId::new());
        let leases = SqlxCameraLeaseRepo::new(f.pool.clone());
        let ttl = std::time::Duration::from_secs(60);
        leases.heartbeat(peer, None, ttl).await.unwrap();
        let writes_as = |writer| SqlxChunkRepo::new(f.pool.clone()).with_writer(Some(writer));
        let (as_peer, as_me) = (writes_as(peer), writes_as(me));

        // The peer spools one chunk and has uploaded another; neither is in
        // this process's spool.
        f.chunks = as_peer;
        let (spooled, uploaded) = (f.open("spooled").await, f.open("uploaded").await);
        f.write(&spooled, 0, 1, 64).await;
        f.write(&uploaded, 1, 2, 64).await;
        f.media.seal(&uploaded).await.unwrap();
        f.media = ChunkStore::new(f.backend.clone(), Spool::memory());
        f.chunks = as_me;

        assert_eq!(f.recover().await, RecoveryReport::default());
        let retried = retry_unowned_chunks(&f.media, &f.chunks, &f.segments, &f.recordings).await;
        assert_eq!(retried.unwrap(), RecoveryReport::default());

        leases.leave(peer).await.unwrap();
        let sealed = RecoveryReport {
            sealed: 1,
            ..RecoveryReport::default()
        };
        assert_eq!(f.recover().await, sealed);
        let state = async |key: &StorageKey| f.chunks.get(key.as_str()).await.unwrap();
        assert_eq!(state(&uploaded).await.unwrap().state, ChunkState::Sealed);
        assert_eq!(state(&spooled).await.unwrap().state, ChunkState::Open);
        let index = f.segments.list_for_chunk(spooled.as_str()).await.unwrap();
        assert_eq!(index.len(), 1, "its fragments wait with it");
    }

    /// Issue #148: a server beside others is killed as it opens a chunk,
    /// just before the chunk's row is committed or just after. Its machine
    /// settles the chunk as soon as it is back, and no other server does.
    #[tokio::test]
    #[allow(clippy::panic, reason = "the writer dies at this exact step")]
    async fn a_writer_killed_opening_a_chunk_leaves_nothing_once_its_server_is_back() {
        use falcon_core::ReplicaId;
        use falcon_db::MockChunkRepo;

        for committed in [false, true] {
            let spool = tempfile::tempdir().unwrap();
            let mut f = Fixture::with_spool(Spool::dir(spool.path())).await;
            let replica = |f: &Fixture| f.chunks.clone().with_writer(Some(ReplicaId::new()));

            // It dies in the call that commits the row; whether the row was
            // committed by then is up to the test.
            let row = Arc::new(std::sync::Mutex::new(None));
            let mut dies = MockChunkRepo::new();
            let asked = row.clone();
            dies.expect_open().returning(move |chunk| {
                *asked.lock().unwrap() = Some(chunk.clone());
                panic!("killed");
            });
            let writer = crate::chunking::ChunkWriter::new(
                f.camera_id,
                "c".into(),
                std::time::Duration::from_secs(60),
                Arc::new(f.media.clone()),
                Arc::new(dies),
            );
            let (recording, second) = (f.recording_id, std::time::Duration::from_secs(1));
            let killed = tokio::spawn(async move {
                let body = Bytes::from_static(b"fragment");
                writer
                    .append(recording, 0, Timestamp::now(), second, body, false)
                    .await
            });
            assert!(killed.await.unwrap_err().is_panic());
            let row = row.lock().unwrap().take().unwrap();
            if committed {
                replica(&f).open(&row).await.unwrap();
            }

            // Another server cannot know that nothing was written.
            let elsewhere = ChunkStore::new(f.backend.clone(), Spool::memory());
            let survivor = replica(&f);
            recover_open_chunks(&elsewhere, &survivor, &f.segments, &f.recordings)
                .await
                .unwrap();
            retry_unowned_chunks(&elsewhere, &survivor, &f.segments, &f.recordings)
                .await
                .unwrap();
            let open = survivor.list_open(10).await.unwrap();
            assert_eq!(open.len(), usize::from(committed));

            // Its machine is back, as a new replica over the same spool.
            f.chunks = replica(&f);
            f.recover().await;
            let left = f.chunks.list_open(10).await.unwrap();
            assert_eq!(left, [], "row committed: {committed}");
            assert_eq!(f.media.spooled().await.unwrap(), []);
        }
    }

    /// A writer whose chunk's row is refused leaves no spool entry behind,
    /// and one that opens a chunk still in the spool leaves its bytes alone.
    #[tokio::test]
    async fn a_chunk_that_cannot_be_opened_leaves_the_spool_as_it_was() {
        let f = Fixture::new().await;
        let write = async |recording| {
            let writer = crate::chunking::ChunkWriter::new(
                f.camera_id,
                "c".into(),
                std::time::Duration::from_secs(60),
                Arc::new(f.media.clone()),
                Arc::new(f.chunks.clone()),
            );
            let second = std::time::Duration::from_secs(1);
            let body = Bytes::from_static(b"fragment");
            writer
                .append(recording, 0, Timestamp::now(), second, body, false)
                .await
        };
        // The database refuses a chunk of a recording it does not have.
        write(RecordingId::new()).await.unwrap_err();
        assert_eq!(f.media.spooled().await.unwrap(), []);
        assert_eq!(f.chunks.list_open(10).await.unwrap(), []);

        let first = write(f.recording_id).await.unwrap();
        let key = StorageKey::new(first.key).unwrap();
        f.index(&key, 0, first.range).await;
        write(f.recording_id).await.unwrap_err();
        assert_eq!(f.recover().await.sealed, 1);
        assert_eq!(f.indexed(&key).await, [0]);
    }

    /// A server that lost its lease counts as gone and may still run: the
    /// fragment it indexes after others looked at its empty chunk is kept.
    #[tokio::test]
    async fn a_gone_writers_empty_chunk_waits_for_a_late_fragment() {
        use falcon_core::ReplicaId;

        let mut f = Fixture::new().await;
        let writes_as_new = |f: &Fixture| f.chunks.clone().with_writer(Some(ReplicaId::new()));
        f.chunks = writes_as_new(&f);
        let key = f.open("late").await;

        let elsewhere = ChunkStore::new(f.backend.clone(), Spool::memory());
        let survivor = writes_as_new(&f);
        let nothing = RecoveryReport::default();
        for report in [
            recover_open_chunks(&elsewhere, &survivor, &f.segments, &f.recordings).await,
            retry_unowned_chunks(&elsewhere, &survivor, &f.segments, &f.recordings).await,
        ] {
            assert_eq!(report.unwrap(), nothing);
        }

        f.write(&key, 0, 1, 64).await;
        f.chunks = writes_as_new(&f);
        assert_eq!(f.recover().await.sealed, 1);
        assert_eq!(f.indexed(&key).await, [0]);
    }

    /// The chunk of a replica that never came back goes in the end.
    #[tokio::test]
    async fn a_gone_writers_chunk_is_given_up_after_a_day() {
        use falcon_core::ReplicaId;

        let mut f = Fixture::new().await;
        let old = Timestamp::now() - WRITER_GRACE;
        let chunk = Chunk {
            storage_key: "c/old.chunk".into(),
            recording_id: f.recording_id,
            camera_id: f.camera_id,
            started_at: old,
            ended_at: old,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: falcon_db::ChunkTier::Pending,
        };
        f.chunks.open(&chunk).await.unwrap();
        f.chunks = f.chunks.clone().with_writer(Some(ReplicaId::new()));
        assert_eq!(f.recover().await.deleted, 1);
    }

    /// Issue #72: over a store that is not the database's, an open chunk
    /// whose object is absent keeps its rows, and a spool entry no row
    /// names keeps its bytes, at boot and at runtime.
    #[tokio::test]
    async fn nothing_is_reconciled_against_a_store_that_does_not_match() {
        let mut f = Fixture::new().await;
        let lost = f.open("lost").await;
        f.write(&lost, 0, 1, 64).await;
        f.media.discard_spooled(&lost).await.unwrap();
        let newer = StorageKey::new("c/newer.chunk").unwrap();
        f.media.begin(&newer).await.unwrap();
        let store = crate::test_helpers::foreign_store(&f.backend).await;
        let identities = falcon_storage::StoreIdentities::new(vec![store.clone()]);
        f.media = f.media.clone().with_identities(identities);

        recover_open_chunks(&f.media, &f.chunks, &f.segments, &f.recordings)
            .await
            .unwrap_err();
        retry_unowned_chunks(&f.media, &f.chunks, &f.segments, &f.recordings)
            .await
            .unwrap_err();
        let index = f.segments.list_for_chunk(lost.as_str()).await.unwrap();
        assert_eq!(index.len(), 1);
        assert!(f.chunks.get(lost.as_str()).await.unwrap().is_some());
        assert_eq!(f.media.spooled().await.unwrap(), vec![newer]);

        store.adopt().await.unwrap();
        let report = f.recover().await;
        assert_eq!((report.deleted, report.spool_discarded), (1, 1));
    }
}
