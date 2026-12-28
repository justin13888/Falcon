//! What was deleted of a camera's footage, and why (adr/0095).

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_db::{Chunk, ChunkState, ChunkTier, DeletionReason, Role};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use support::{Harness, VIEWER};

#[tokio::test]
async fn a_missing_range_says_why_it_is_missing() {
    let h = Harness::new().await;
    let repos = &h.infra.repos;
    let camera = h.infra.insert_camera("porch").await.unwrap();
    let start: Timestamp = "2026-01-01T10:00:00Z".parse().unwrap();
    let recording = repos.recordings.start(camera, start).await.unwrap();
    let chunk = Chunk {
        storage_key: "cameras/x/chunk-00000000.chunk".into(),
        recording_id: recording.id,
        camera_id: camera,
        started_at: start,
        ended_at: start,
        size_bytes: 0,
        state: ChunkState::Open,
        motion: false,
        tier: ChunkTier::Pending,
    };
    repos.chunks.open(&chunk).await.unwrap();
    let (key, end) = (&chunk.storage_key, start + SignedDuration::from_mins(1));
    repos.chunks.seal(key, end, 100, false).await.unwrap();
    let evicted = Some(DeletionReason::Evicted);
    repos.chunks.delete(key, evicted).await.unwrap();

    let ask = async |who: &str, from: &str, to: &str| {
        let path = format!("/api/cameras/{camera}/footage-deletions?from={from}&to={to}");
        h.client.get(&path).bearer(who).send().await
    };
    let (nine, ten, noon) = (
        "2026-01-01T09:00:00Z",
        "2026-01-01T10:00:00Z",
        "2026-01-01T12:00:00Z",
    );
    let mut listed: Vec<Value> = ask(VIEWER, nine, noon).await.json();
    assert!(listed[0]["deleted_at"].take().is_string());
    assert_eq!(
        listed,
        [json!({
            "reason": "evicted",
            "from": ten,
            "to": "2026-01-01T10:01:00Z",
            "chunks": 1,
            "size_bytes": 100,
            "deleted_at": null,
        })]
    );
    let before: Vec<Value> = ask(VIEWER, nine, ten).await.json();
    assert!(before.is_empty());
    ask(VIEWER, noon, nine).await.assert_status(400);
    let (_, narrow) = h.account("nina", Role::Viewer).await;
    ask(&narrow, nine, noon).await.assert_status(404);
}
