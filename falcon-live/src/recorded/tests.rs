#![allow(clippy::unwrap_used)]

use falcon_db::{ChunkRepo as _, SqlxChunkRepo};

use super::*;
use crate::test_helpers::Footage;

/// Sequences restart at 0 per recording, so a segment is found by the pair
/// and never by its sequence alone (stream/hls.md D8).
#[tokio::test]
async fn a_segment_is_named_by_its_recording_and_sequence() {
    let footage = Footage::new().await;
    let (a, b) = (footage.recording().await, footage.recording().await);
    let now = Timestamp::now();
    footage.segment(a, 0, now, b"a-seg-0").await;
    footage.segment(b, 0, now, b"b-seg-0").await;
    let recorded = footage.recorded(footage.camera_id);
    assert_eq!(
        recorded.segment_bytes(a, 0).await.unwrap().unwrap(),
        "a-seg-0"
    );
    assert_eq!(
        recorded.segment_bytes(b, 0).await.unwrap().unwrap(),
        "b-seg-0"
    );
    for (recording, sequence) in [(a, 1), (RecordingId::new(), 0)] {
        assert_eq!(
            recorded.segment_bytes(recording, sequence).await.unwrap(),
            None
        );
    }
}

/// A second viewer is served from memory, and only for as long as the
/// footage exists and only under its own camera.
#[tokio::test]
async fn a_cached_segment_is_served_while_its_row_allows() {
    let footage = Footage::new().await;
    let recording = footage.recording().await;
    let key = footage
        .segment(recording, 0, Timestamp::now(), b"seg-0")
        .await;
    let recorded = footage.recorded(footage.camera_id);
    assert_eq!(
        recorded.segment_bytes(recording, 0).await.unwrap().unwrap(),
        "seg-0"
    );

    footage
        .storage
        .delete(&StorageKey::new(&key).unwrap())
        .await
        .unwrap();
    assert_eq!(
        recorded.segment_bytes(recording, 0).await.unwrap().unwrap(),
        "seg-0",
        "the second read must not need storage"
    );

    let elsewhere = RecordedHls {
        camera_id: CameraId::new(),
        ..recorded.clone()
    };
    assert_eq!(elsewhere.segment_bytes(recording, 0).await.unwrap(), None);

    SqlxChunkRepo::new(footage.pool.clone())
        .delete(&key)
        .await
        .unwrap();
    assert_eq!(recorded.segment_bytes(recording, 0).await.unwrap(), None);
}

/// Init bytes are a decoder configuration: another camera's recording, or an
/// unknown one, has none here.
#[tokio::test]
async fn an_init_segment_is_served_only_under_its_own_camera() {
    let footage = Footage::new().await;
    let recording = footage.recording().await;
    footage.init(recording, b"init").await;
    let own = footage.recorded(footage.camera_id);
    assert_eq!(
        own.init_bytes_for(recording).await.unwrap().unwrap(),
        "init"
    );
    assert_eq!(own.init_bytes_for(RecordingId::new()).await.unwrap(), None);
    let other = footage.recorded(CameraId::new());
    assert_eq!(other.init_bytes_for(recording).await.unwrap(), None);
}

/// A recording from before migration 0004 names no init key: its init is
/// beside its own segments, and with no segment there is none, never another
/// recording's.
#[tokio::test]
async fn a_legacy_recordings_init_is_found_beside_its_own_segments() {
    let footage = Footage::new().await;
    let (empty, legacy) = (footage.recording().await, footage.recording().await);
    let key = footage.segment(legacy, 0, Timestamp::now(), b"seg").await;
    footage
        .put(&key.replace("seg-00000000", "init"), b"legacy-init")
        .await;
    let recorded = footage.recorded(footage.camera_id);
    assert_eq!(
        recorded.init_bytes_for(legacy).await.unwrap().unwrap(),
        "legacy-init"
    );
    assert_eq!(recorded.init_bytes_for(empty).await.unwrap(), None);
}
