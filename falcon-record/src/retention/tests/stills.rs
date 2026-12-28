//! Still-frame retention (adr/0065).

use falcon_core::{StillId, StillKind, StillRow};
use falcon_db::{DbError, SqlxStillRepo, StillFilter};

use super::*;

impl Fixture {
    fn stills(&self) -> Arc<dyn StillRepo> {
        Arc::new(SqlxStillRepo::new(self.pool.clone()))
    }

    /// A stored still covering `[from, to]`, row and object.
    async fn still(
        &self,
        camera_id: CameraId,
        kind: StillKind,
        from: Timestamp,
        to: Timestamp,
    ) -> StillRow {
        let id = StillId::new();
        let row = StillRow {
            id,
            camera_id,
            kind,
            review_item_id: None,
            label: None,
            started_at: from,
            ended_at: to,
            width: 16,
            height: 16,
            tiles: None,
            storage_key: StillRow::key(camera_id, id),
            size_bytes: 1,
        };
        self.stills().insert(&row).await.unwrap();
        self.storage
            .put(
                &StorageKey::new(row.storage_key.clone()).unwrap(),
                Bytes::from_static(b"x"),
                ContentType::octet_stream(),
            )
            .await
            .unwrap();
        row
    }

    /// Whether the still survives, asserting its row and object go together.
    async fn has(&self, still: &StillRow) -> bool {
        let row = self.stills().get(still.id).await.unwrap().is_some();
        let object = self
            .storage
            .head(&StorageKey::new(still.storage_key.clone()).unwrap())
            .await
            .unwrap()
            .is_some();
        assert_eq!(row, object, "a still's row and object go together");
        row
    }
}

#[tokio::test]
async fn event_stills_live_as_long_as_event_footage() {
    let f = Fixture::new().await;
    let (kept_30, _) = f.camera().await;
    let (forever, _) = f.camera().await;
    let sweeper = f
        .sweeper(vec![
            (kept_30, settings(RecordingMode::Continuous, 7, 30)),
            (forever, settings(RecordingMode::Continuous, 7, 0)),
        ])
        .with_stills(f.stills());
    let mut kept = Vec::new();
    let mut gone = Vec::new();
    for kind in [StillKind::Snapshot, StillKind::Thumbnail] {
        let (old, recent) = (now() - days(31), now() - days(29));
        gone.push(f.still(kept_30, kind, old, old).await);
        kept.push(f.still(kept_30, kind, recent, recent).await);
        kept.push(
            f.still(forever, kind, now() - days(399), now() - days(399))
                .await,
        );
    }

    let report = sweeper.sweep_at(now()).await.unwrap();

    assert_eq!(report.stills, gone.len());
    for still in &gone {
        assert!(!f.has(still).await);
    }
    for still in &kept {
        assert!(f.has(still).await);
    }
}

#[tokio::test]
async fn a_preview_goes_in_the_sweep_that_deletes_its_footage() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let sweeper = f
        .sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 7, 30))])
        .with_stills(f.stills());
    // Its footage expires in this sweep.
    let old = now() - days(8);
    f.sealed(cam, 1, old).await;
    let expired = f.still(cam.0, StillKind::Preview, old - mins(3), old).await;
    // Footage of its time remains.
    let recent = now() - days(1);
    let chunk = f.sealed(cam, 2, recent).await;
    let shown = f
        .still(
            cam.0,
            StillKind::Preview,
            recent - mins(3),
            recent + mins(2),
        )
        .await;
    // Too recent to judge: its footage may not be recorded yet.
    let settling = f
        .still(cam.0, StillKind::Preview, now() - mins(6), now() - mins(1))
        .await;

    // The first sweep tiers the old chunk and, as it is past its window,
    // deletes it.
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.has(&expired).await);
    assert!(f.has(&shown).await);
    assert!(f.has(&settling).await);

    // Disk-pressure eviction or anything else that deletes footage takes
    // the preview with it.
    f.chunks.delete(&chunk.0.storage_key, None).await.unwrap();
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.has(&shown).await);
}

#[tokio::test]
async fn a_deleted_cameras_stills_are_deleted() {
    let f = Fixture::new().await;
    let sweeper = f.sweeper(Vec::new()).with_stills(f.stills());
    let gone = CameraId::new();
    let old = now() - mins(30);
    let snapshot = f.still(gone, StillKind::Snapshot, old, old).await;
    let preview = f.still(gone, StillKind::Preview, old, old).await;

    assert_eq!(sweeper.sweep_at(now()).await.unwrap().stills, 2);
    assert!(!f.has(&snapshot).await);
    assert!(!f.has(&preview).await);
}

#[tokio::test]
async fn a_still_whose_object_never_arrived_is_forgotten() {
    let f = Fixture::new().await;
    let sweeper = f.sweeper(Vec::new()).with_stills(f.stills());
    let old = now() - mins(30);
    let still = f
        .still(CameraId::new(), StillKind::Snapshot, old, old)
        .await;
    f.storage
        .delete(&StorageKey::new(still.storage_key.clone()).unwrap())
        .await
        .unwrap();

    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.has(&still).await);
}

/// A held event keeps its footage and its pictures (adr/0066).
#[tokio::test]
async fn a_hold_keeps_stills_until_it_is_released() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let sweeper = f
        .sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 7, 30))])
        .with_stills(f.stills());
    let old = now() - days(40);
    f.sealed(cam, 1, old).await;
    let snapshot = f.still(cam.0, StillKind::Snapshot, old, old).await;
    let preview = f.still(cam.0, StillKind::Preview, old - mins(3), old).await;
    let holds = SqlxHoldRepo::new(f.pool.clone());
    let hold = Hold {
        id: HoldId::new(),
        camera_id: cam.0,
        review_item_id: None,
        from: old - mins(1),
        to: Some(old),
        created_by: "user:a".into(),
        created_at: now(),
    };
    holds.create(&hold).await.unwrap();

    sweeper.sweep_at(now()).await.unwrap();
    assert!(f.has(&snapshot).await);
    assert!(f.has(&preview).await);

    holds.delete(hold.id).await.unwrap();
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.has(&snapshot).await);
    assert!(!f.has(&preview).await);
}

/// A still repository that delegates everything to the fixture's, placing a
/// hold right after the event stills are listed, so that the listing names
/// one held by the time it is reached.
struct HeldAfterListing {
    inner: Arc<dyn StillRepo>,
    holds: SqlxHoldRepo,
    late: parking_lot::Mutex<Option<Hold>>,
}

#[async_trait::async_trait]
impl StillRepo for HeldAfterListing {
    async fn insert(&self, still: &StillRow) -> Result<(), DbError> {
        self.inner.insert(still).await
    }
    async fn get(&self, id: StillId) -> Result<Option<StillRow>, DbError> {
        self.inner.get(id).await
    }
    async fn list(
        &self,
        filter: &StillFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        self.inner.list(filter, limit, offset).await
    }
    async fn list_event_stills(
        &self,
        camera_id: CameraId,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        let listed = self
            .inner
            .list_event_stills(camera_id, ended_before, limit)
            .await?;
        let late = self.late.lock().take();
        if let Some(hold) = late {
            self.holds.create(&hold).await.unwrap();
        }
        Ok(listed)
    }
    async fn is_held(&self, id: StillId) -> Result<bool, DbError> {
        self.inner.is_held(id).await
    }
    async fn list_previews_without_footage(
        &self,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        self.inner
            .list_previews_without_footage(ended_before, limit)
            .await
    }
    async fn list_without_camera(
        &self,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        self.inner.list_without_camera(ended_before, limit).await
    }
    async fn delete(&self, id: StillId) -> Result<(), DbError> {
        self.inner.delete(id).await
    }
}

/// A hold placed after a sweep listed its stills still keeps the one it
/// covers, and the rest of the listing goes.
#[tokio::test]
async fn a_hold_placed_after_the_stills_were_listed_is_honoured() {
    let f = Fixture::new().await;
    let (cam, _) = f.camera().await;
    let old = now() - days(40);
    let held = f.still(cam, StillKind::Snapshot, old, old).await;
    let later = old + mins(10);
    let free = f.still(cam, StillKind::Snapshot, later, later).await;
    let stills = Arc::new(HeldAfterListing {
        inner: f.stills(),
        holds: SqlxHoldRepo::new(f.pool.clone()),
        late: parking_lot::Mutex::new(Some(Hold {
            id: HoldId::new(),
            camera_id: cam,
            review_item_id: None,
            from: old - mins(1),
            to: Some(old + mins(1)),
            created_by: "user:a".into(),
            created_at: now(),
        })),
    });
    let sweeper = f
        .sweeper(vec![(cam, settings(RecordingMode::Continuous, 7, 30))])
        .with_stills(stills.clone());

    let report = sweeper.sweep_at(now()).await.unwrap();

    assert!(stills.late.lock().is_none(), "the hold came mid-sweep");
    assert_eq!(report.stills, 1);
    assert!(f.has(&held).await);
    assert!(!f.has(&free).await);
}
