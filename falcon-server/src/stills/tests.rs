#![allow(clippy::unwrap_used)]

use falcon_core::{CameraId, StillId, StillKind};
use falcon_storage::MemoryDekStore;
use jiff::Timestamp;
use testkit::{TestInfra, envelope_over};

use super::*;

const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, b'p', b'i', b'x', 0xFF, 0xD9];

fn still(camera_id: CameraId) -> StillRow {
    let id = StillId::new();
    let now = Timestamp::now();
    StillRow {
        id,
        camera_id,
        kind: StillKind::Snapshot,
        review_item_id: None,
        label: None,
        started_at: now,
        ended_at: now,
        width: 4,
        height: 4,
        tiles: None,
        storage_key: StillRow::key(camera_id, id),
        size_bytes: JPEG.len() as u64,
    }
}

/// Stills over `infra`, sealed under `key` or failing without one.
fn sealed(infra: &TestInfra, key: Option<[u8; 32]>) -> MediaStills {
    let media = ChunkStore::clone(&infra.media)
        .with_encryption(envelope_over(key, Arc::new(MemoryDekStore::default())));
    MediaStills::new(Arc::new(media), infra.repos.stills.clone())
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Acceptance of #36: with encryption on, what is stored is not the
/// picture, and it opens only as the camera's own.
#[tokio::test]
async fn a_still_is_sealed_under_its_cameras_key() {
    let infra = TestInfra::new().await.unwrap();
    let stills = sealed(&infra, Some([7; 32]));
    let mine = still(CameraId::new());
    stills.put(&mine, Bytes::from_static(JPEG)).await.unwrap();

    let key = StorageKey::new(mine.storage_key.clone()).unwrap();
    let stored = infra.storage.get(&key).await.unwrap();
    assert!(
        !contains(&stored, b"pix"),
        "the picture is readable at rest"
    );
    assert_eq!(stills.open(&mine).await.unwrap().unwrap(), JPEG);

    let claimed = StillRow {
        camera_id: CameraId::new(),
        ..mine
    };
    assert!(
        stills.open(&claimed).await.is_err(),
        "another camera's key opened it"
    );
}

#[tokio::test]
async fn a_still_that_cannot_be_stored_leaves_nothing() {
    let infra = TestInfra::new().await.unwrap();
    let stills = sealed(&infra, None);
    let still = still(CameraId::new());
    assert!(stills.put(&still, Bytes::from_static(JPEG)).await.is_err());
    assert_eq!(infra.repos.stills.get(still.id).await.unwrap(), None);
    let key = StorageKey::new(still.storage_key).unwrap();
    assert!(infra.storage.head(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn a_still_whose_object_is_gone_opens_as_none() {
    let infra = TestInfra::new().await.unwrap();
    let stills = MediaStills::new(infra.media.clone(), infra.repos.stills.clone());
    assert_eq!(stills.open(&still(CameraId::new())).await.unwrap(), None);
}
