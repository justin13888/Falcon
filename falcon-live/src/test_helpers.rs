//! Test-only helpers shared across unit tests in this crate.
//!
//! Not part of the public API; gated behind `#[cfg(test)]` so it's only
//! compiled into the test binary.

#![cfg(test)]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use falcon_core::{CameraId, CameraState};
use falcon_db::{
    Camera, CameraRepo, Chunk, ChunkRepo, ChunkState, Pool, Segment, SegmentRepo, SqlxChunkRepo,
    SqlxSegmentRepo,
};
use falcon_storage::{ChunkStore, Spool, Storage};
use jiff::Timestamp;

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
