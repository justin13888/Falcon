//! Test-only helpers shared across unit tests in this crate.
//!
//! Not part of the public API; gated behind `#[cfg(test)]` so it's only
//! compiled into the test binary.

#![cfg(test)]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::{CameraId, CameraState, RecordingId, SegmentId};
use falcon_db::{
    Camera, CameraRepo, Chunk, ChunkRepo, ChunkState, Pool, RecordingRepo, Segment, SegmentRepo,
    SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo, SqlxSegmentRepo,
};
use falcon_storage::{ChunkStore, ContentType, OpendalStorage, Spool, Storage, StorageKey};
use jiff::Timestamp;

use crate::cache::FragmentCache;
use crate::recorded::RecordedHls;

/// A media store over `storage` with an in-memory spool and no encryption.
pub(crate) fn media(storage: Arc<dyn Storage>) -> Arc<ChunkStore> {
    Arc::new(ChunkStore::new(storage, Spool::memory()))
}

/// Index `seg` as the only fragment of its own sealed chunk: the chunk row
/// its index row requires (migration 0010), then the row itself.
pub(crate) async fn insert_fragment(pool: &Pool, seg: &Segment) {
    let chunks = SqlxChunkRepo::new(pool.clone());
    chunks
        .open(&Chunk {
            storage_key: seg.storage_key.clone(),
            recording_id: seg.recording_id,
            camera_id: seg.camera_id,
            started_at: seg.started_at,
            ended_at: seg.started_at,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: falcon_db::ChunkTier::Pending,
        })
        .await
        .unwrap();
    SqlxSegmentRepo::new(pool.clone())
        .insert(seg)
        .await
        .unwrap();
    chunks
        .seal(
            &seg.storage_key,
            seg.started_at,
            seg.byte_offset + seg.size_bytes,
            true,
        )
        .await
        .unwrap();
}

pub(crate) async fn insert_camera<R: CameraRepo>(repo: &R, id: CameraId) {
    let cam = Camera {
        id,
        name: format!("camera-{id}"),
        url: "synthetic://".into(),
        transport: "tcp".into(),
        state: CameraState::Healthy,
        state_detail: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    repo.create(&cam).await.unwrap();
}

/// One camera whose footage is written by hand, recording by recording.
pub(crate) struct Footage {
    pub pool: Pool,
    pub camera_id: CameraId,
    pub storage: Arc<dyn Storage>,
    pub recordings: Arc<dyn RecordingRepo>,
}

impl Footage {
    pub(crate) async fn new() -> Self {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera_id = CameraId::new();
        insert_camera(&SqlxCameraRepo::new(pool.clone()), camera_id).await;
        Self {
            camera_id,
            storage: Arc::new(OpendalStorage::memory().unwrap()),
            recordings: Arc::new(SqlxRecordingRepo::new(pool.clone())),
            pool,
        }
    }

    /// The recorded footage of `camera_id`, with room to cache 1 KiB of it.
    pub(crate) fn recorded(&self, camera_id: CameraId) -> RecordedHls {
        RecordedHls::new(
            camera_id,
            media(self.storage.clone()),
            Arc::new(SqlxSegmentRepo::new(self.pool.clone())),
            self.recordings.clone(),
            Arc::new(FragmentCache::new(1024)),
        )
    }

    pub(crate) async fn put(&self, key: &str, bytes: &[u8]) {
        self.storage
            .put(
                &StorageKey::new(key).unwrap(),
                Bytes::copy_from_slice(bytes),
                ContentType::new("video/mp4"),
            )
            .await
            .unwrap();
    }

    /// A recording whose id sorts after every earlier one's.
    pub(crate) async fn recording(&self) -> RecordingId {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        self.recordings
            .start(self.camera_id, Timestamp::now())
            .await
            .unwrap()
            .id
    }

    /// Store `bytes` as a recording's init segment, named by its row.
    pub(crate) async fn init(&self, recording: RecordingId, bytes: &[u8]) {
        let key = format!("cameras/{}/inits/{recording}.m4s", self.camera_id);
        self.put(&key, bytes).await;
        self.recordings.set_init_key(recording, &key).await.unwrap();
    }

    /// Store a two-second segment holding `bytes`, and return its key.
    pub(crate) async fn segment(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        started_at: Timestamp,
        bytes: &[u8],
    ) -> String {
        let key = format!(
            "cameras/{}/segments/recording-{recording_id}/seg-{sequence:08}.m4s",
            self.camera_id
        );
        self.put(&key, bytes).await;
        insert_fragment(
            &self.pool,
            &Segment {
                id: SegmentId::new(),
                recording_id,
                camera_id: self.camera_id,
                sequence,
                started_at,
                duration_seconds: 2.0,
                size_bytes: bytes.len() as u64,
                storage_key: key.clone(),
                byte_offset: 0,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: true,
            },
        )
        .await;
        key
    }
}
