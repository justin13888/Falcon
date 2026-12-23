//! `/api/stills` and `/api/cameras/{id}/snapshot` (adr/0064): listing,
//! images, and who may see them.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_api::{Snapshot, SnapshotError, SnapshotSource};
use falcon_core::{
    CameraId, PreviewTiles, ReviewItemId, StillId, StillKind, StillRow, StillStore as _,
};
use falcon_db::Role;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use support::{Harness, MemoryStills, Options, VIEWER};

const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xD9];

fn at(minutes: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_mins(minutes)
}

fn still(camera_id: CameraId, kind: StillKind, from: Timestamp, to: Timestamp) -> StillRow {
    let id = StillId::new();
    StillRow {
        id,
        camera_id,
        kind,
        review_item_id: None,
        label: None,
        started_at: from,
        ended_at: to,
        width: 960,
        height: 90,
        tiles: None,
        storage_key: StillRow::key(camera_id, id),
        size_bytes: JPEG.len() as u64,
    }
}

/// A harness with an image store the test can fill.
async fn harness() -> (Harness, Arc<MemoryStills>) {
    let images = Arc::new(MemoryStills::default());
    let h = Harness::with(Options {
        stills: images.clone(),
        ..Options::default()
    })
    .await;
    (h, images)
}

async fn list(h: &Harness, token: &str, query: &str) -> Vec<Value> {
    let path = format!("/api/stills{query}");
    let res = h.client.get(&path).bearer(token).send().await;
    res.assert_status(200);
    res.json::<Value>().as_array().unwrap().clone()
}

#[tokio::test]
async fn stills_are_listed_and_filtered() {
    let (h, _) = harness().await;
    let camera = h.camera("porch").await;
    let item = ReviewItemId::new();
    let thumbnail = StillRow {
        review_item_id: Some(item),
        label: Some("person".into()),
        ..still(camera, StillKind::Thumbnail, at(3), at(3))
    };
    let preview = StillRow {
        tiles: Some(PreviewTiles {
            columns: 2,
            width: 160,
            height: 90,
            offsets_ms: vec![0, 10_000],
        }),
        ..still(camera, StillKind::Preview, at(0), at(5))
    };
    for row in [&preview, &thumbnail] {
        h.infra.repos.stills.insert(row).await.unwrap();
    }

    let all = list(&h, VIEWER, "").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0]["id"], thumbnail.id.to_string());
    assert_eq!(all[0]["kind"], "thumbnail");
    assert_eq!(all[0]["review_item_id"], item.to_string());
    assert_eq!(all[0]["label"], "person");
    assert_eq!(
        all[1]["tiles"],
        json!({"columns": 2, "width": 160, "height": 90, "offsets_ms": [0, 10_000]})
    );
    assert!(
        all[0].get("storage_key").is_none(),
        "where it is stored is the server's business"
    );

    for (query, expected) in [
        (format!("?review_item_id={item}"), &thumbnail),
        (format!("?camera_id={camera}&kind=preview"), &preview),
        (format!("?since={}", at(4)), &preview),
        ("?limit=1&offset=1".into(), &preview),
    ] {
        let rows = list(&h, VIEWER, &query).await;
        assert_eq!(rows.len(), 1, "{query}");
        assert_eq!(rows[0]["id"], expected.id.to_string(), "{query}");
    }
}

#[tokio::test]
async fn an_image_is_served_until_it_is_gone() {
    let (h, images) = harness().await;
    let camera = h.camera("porch").await;
    let row = still(camera, StillKind::Snapshot, at(0), at(0));
    h.infra.repos.stills.insert(&row).await.unwrap();
    let path = format!("/api/stills/{}/image", row.id);

    // Its row exists, but its object does not (yet).
    let res = h.client.get(&path).bearer(VIEWER).send().await;
    res.assert_status(404);

    images.put(&row, Bytes::from_static(JPEG)).await.unwrap();
    let res = h.client.get(&path).bearer(VIEWER).send().await;
    res.assert_status(200);
    res.assert_header("content-type", "image/jpeg");
    res.assert_header("cache-control", "private, max-age=3600");
    assert_eq!(&res.bytes()[..], JPEG);

    let unknown = format!("/api/stills/{}/image", StillId::new());
    let res = h.client.get(&unknown).bearer(VIEWER).send().await;
    res.assert_status(404);
}

/// A camera's stills and snapshot need its grant, like its footage, and a
/// camera that is not granted looks like one that does not exist.
#[tokio::test]
async fn pictures_of_an_ungranted_camera_are_not_found() {
    let images = Arc::new(MemoryStills::default());
    let h = Harness::with(Options {
        stills: images.clone(),
        snapshots: Arc::new(Fixed(Ok(shown()))),
        ..Options::default()
    })
    .await;
    let (mine, other) = (h.camera("mine").await, h.camera("other").await);
    let (user, token) = h.account("gail", Role::Viewer).await;
    h.grant(user, &[mine]).await;
    for camera in [mine, other] {
        let row = still(camera, StillKind::Snapshot, at(0), at(0));
        h.infra.repos.stills.insert(&row).await.unwrap();
        images.put(&row, Bytes::from_static(JPEG)).await.unwrap();
        let expected = if camera == mine { 200 } else { 404 };
        for path in [
            format!("/api/stills/{}/image", row.id),
            format!("/api/cameras/{camera}/snapshot"),
        ] {
            let res = h.client.get(&path).bearer(&token).send().await;
            res.assert_status(expected);
        }
    }
    let rows = list(&h, &token, "").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["camera_id"], mine.to_string());
    for path in [
        "/api/stills".to_string(),
        format!("/api/cameras/{mine}/snapshot"),
    ] {
        h.client.get(&path).send().await.assert_status(401);
    }
}

/// Answers every snapshot alike.
struct Fixed(Result<Snapshot, SnapshotError>);

#[async_trait]
impl SnapshotSource for Fixed {
    async fn snapshot(&self, _camera_id: CameraId) -> Result<Snapshot, SnapshotError> {
        self.0.clone()
    }
}

fn shown() -> Snapshot {
    Snapshot {
        jpeg: Bytes::from_static(JPEG),
        captured_at: at(0),
    }
}

async fn snapshot_of(answer: Result<Snapshot, SnapshotError>) -> (Harness, String) {
    let h = Harness::with(Options {
        snapshots: Arc::new(Fixed(answer)),
        ..Options::default()
    })
    .await;
    let camera = h.camera("porch").await;
    (h, format!("/api/cameras/{camera}/snapshot"))
}

#[tokio::test]
async fn a_snapshot_is_a_fresh_jpeg_that_says_when_it_was_taken() {
    let (h, path) = snapshot_of(Ok(shown())).await;
    let res = h.client.get(&path).bearer(VIEWER).send().await;
    res.assert_status(200);
    res.assert_header("content-type", "image/jpeg");
    res.assert_header("cache-control", "no-store");
    res.assert_header("falcon-captured-at", &at(0).to_string());
    assert_eq!(&res.bytes()[..], JPEG);

    let unknown = format!("/api/cameras/{}/snapshot", CameraId::new());
    let res = h.client.get(&unknown).bearer(VIEWER).send().await;
    res.assert_status(404);
}

#[tokio::test]
async fn a_snapshot_that_cannot_be_made_says_why() {
    for (error, status, says) in [
        (SnapshotError::UnsupportedCodec("H.265"), 422, "H.265"),
        (SnapshotError::Undecodable, 422, "decoded"),
        (SnapshotError::NoKeyframe, 503, "keyframe"),
        (SnapshotError::Busy, 503, "again"),
    ] {
        let (h, path) = snapshot_of(Err(error)).await;
        let res = h.client.get(&path).bearer(VIEWER).send().await;
        res.assert_status(status);
        let problem: Value = res.json();
        assert!(
            problem["detail"].as_str().unwrap().contains(says),
            "{problem}"
        );
    }
}
