//! Licence plates live as long as the footage they were read from (adr/0080).

use falcon_core::{DetectionEventRow, EventId};
use falcon_db::SqlxDetectionRepo;

use super::*;

impl Fixture {
    fn detections(&self) -> Arc<dyn DetectionRepo> {
        Arc::new(SqlxDetectionRepo::new(self.pool.clone()))
    }

    /// A row read `at` from `segment`, a plate when there is a text.
    async fn read(
        &self,
        camera_id: CameraId,
        segment: Option<SegmentId>,
        at: Timestamp,
        plate: Option<&str>,
    ) -> EventId {
        let row = DetectionEventRow {
            id: EventId::new(),
            camera_id,
            recording_id: None,
            segment_id: segment,
            occurred_at: at,
            label: plate
                .map_or("car", |_| DetectionEventRow::LICENSE_PLATE)
                .into(),
            confidence: 0.9,
            bbox: [0.0, 0.0, 1.0, 1.0],
            acknowledged_at: None,
            review_item_id: None,
            plate: plate.map(str::to_owned),
        };
        self.detections().insert(&row).await.unwrap();
        row.id
    }

    async fn has_row(&self, id: EventId) -> bool {
        self.detections().get(id).await.unwrap().is_some()
    }
}

/// Every way a sweep deletes footage takes its plates in the same sweep, and
/// no detection but a plate.
#[tokio::test]
async fn plates_are_deleted_in_the_sweep_that_deletes_their_footage() {
    let f = Fixture::new().await;
    let expiring = f.camera().await;
    let discarding = f.camera().await;
    let over_quota = f.camera().await;
    let quota = RecordingSettings {
        quota_bytes: 100,
        ..settings(RecordingMode::Continuous, 0, 0)
    };
    let sweeper = f
        .sweeper(vec![
            (expiring.0, settings(RecordingMode::Continuous, 7, 7)),
            (discarding.0, settings(RecordingMode::Events, 7, 7)),
            (over_quota.0, quota),
        ])
        .with_plates(f.detections());
    let (old, recent) = (now() - days(8), now() - days(1));
    let mut rows = Vec::new();
    for (cam, keeps_recent) in [(expiring, true), (discarding, false), (over_quota, true)] {
        for (seq, ended_at, kept) in [(1, old, false), (2, recent, keeps_recent)] {
            let segment = f.sealed(cam, seq, ended_at).await.1.id;
            let at = ended_at - SignedDuration::from_secs(30);
            rows.push((
                f.read(cam.0, Some(segment), at, Some("AB12CDE")).await,
                kept,
            ));
            rows.push((f.read(cam.0, Some(segment), at, None).await, true));
        }
    }

    assert_eq!(sweeper.sweep_at(now()).await.unwrap().plates, 4);
    for (i, (id, kept)) in rows.into_iter().enumerate() {
        assert_eq!(f.has_row(id).await, kept, "row {i}");
    }
}

/// A hold that keeps footage keeps its plates.
#[tokio::test]
async fn held_footage_keeps_its_plates() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let sweeper = f
        .sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 7, 7))])
        .with_plates(f.detections());
    let old = now() - days(8);
    let (chunk, segment) = f.sealed(cam, 1, old).await;
    let plate = f.read(cam.0, Some(segment.id), old, Some("AB12CDE")).await;
    let hold = range_hold(cam.0, chunk.started_at, chunk.ended_at);
    f.holds().create(&hold).await.unwrap();

    sweeper.sweep_at(now()).await.unwrap();
    assert!(f.has_row(plate).await);

    f.holds().delete(hold.id).await.unwrap();
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.has_row(plate).await);
}

/// A plate no footage was stored of goes too, once its footage can no longer
/// be on its way.
#[tokio::test]
async fn plates_never_recorded_are_swept() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let sweeper = f.sweeper(Vec::new()).with_plates(f.detections());
    let old = f.read(cam.0, None, now() - mins(30), Some("AB12CDE")).await;
    let settling = Some(SegmentId::new());
    let settling = f
        .read(cam.0, settling, now() - mins(5), Some("AB12CDE"))
        .await;

    assert_eq!(sweeper.sweep_at(now()).await.unwrap().plates, 1);
    assert!(!f.has_row(old).await);
    assert!(f.has_row(settling).await);
}

/// Eviction does not wait for the next sweep to delete the plates.
#[tokio::test]
async fn eviction_takes_the_plates_of_what_it_deletes() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let bus: Arc<dyn falcon_core::EventBus> = Arc::new(falcon_core::BroadcastEventBus::new(16));
    let sweeper = f
        .sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 0, 0))])
        .with_plates(f.detections())
        .with_store_quota(
            150,
            EvictionConfig {
                horizon: Duration::ZERO,
                watermark_bytes: 0,
                hysteresis_bytes: 0,
            },
            bus,
        );
    let mut plates = Vec::new();
    for (seq, ended_at) in [(1, now() - days(2)), (2, now() - days(1))] {
        let segment = f.sealed(cam, seq, ended_at).await.1.id;
        plates.push(
            f.read(cam.0, Some(segment), ended_at, Some("AB12CDE"))
                .await,
        );
    }

    assert_eq!(sweeper.evict_at(now()).await.unwrap(), 1);
    assert!(!f.has_row(plates[0]).await);
    assert!(f.has_row(plates[1]).await);
}
