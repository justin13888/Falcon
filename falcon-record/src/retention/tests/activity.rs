//! Motion-activity rows live as long as the footage they describe
//! (adr/0070).

use falcon_core::ActivityBucketRow;
use falcon_db::SqlxActivityRepo;

use super::*;

impl Fixture {
    fn activity(&self) -> Arc<dyn ActivityRepo> {
        Arc::new(SqlxActivityRepo::new(self.pool.clone()))
    }

    /// A row in the middle of the one-minute chunk that ends at `ended_at`.
    async fn active(&self, camera_id: CameraId, ended_at: Timestamp) {
        self.activity()
            .upsert(&ActivityBucketRow {
                camera_id,
                started_at: ended_at - SignedDuration::from_secs(30),
                motion_area: 0.5,
                labels: vec!["person".into()],
            })
            .await
            .unwrap();
    }

    /// Whether [`Self::active`]'s row for `ended_at` is still there.
    async fn is_active(&self, camera_id: CameraId, ended_at: Timestamp) -> bool {
        !self
            .activity()
            .series(camera_id, ended_at - mins(1), ended_at, 1)
            .await
            .unwrap()
            .is_empty()
    }
}

/// Every way retention deletes a chunk takes the chunk's activity, and
/// nothing else's, with it.
#[tokio::test]
async fn activity_is_deleted_along_with_its_chunks() {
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
        .with_activity(f.activity());
    let old = now() - days(8);
    let recent = now() - days(1);
    for cam in [expiring, discarding, over_quota] {
        for (seq, ended_at) in [(1, old), (2, recent)] {
            f.sealed(cam, seq, ended_at).await;
            f.active(cam.0, ended_at).await;
        }
    }

    let report = sweeper.sweep_at(now()).await.unwrap();
    assert_eq!(report.activity, 0, "every row had footage");
    assert!(!f.is_active(expiring.0, old).await, "past its window");
    assert!(f.is_active(expiring.0, recent).await);
    assert!(!f.is_active(discarding.0, old).await, "discarded");
    assert!(!f.is_active(discarding.0, recent).await, "discarded");
    assert!(!f.is_active(over_quota.0, old).await, "over quota");
    assert!(f.is_active(over_quota.0, recent).await);
}

#[tokio::test]
async fn held_footage_keeps_its_activity() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let sweeper = f
        .sweeper(vec![(cam.0, settings(RecordingMode::Continuous, 7, 7))])
        .with_activity(f.activity());
    let old = now() - days(8);
    let (chunk, _) = f.sealed(cam, 1, old).await;
    f.active(cam.0, old).await;
    let hold = range_hold(cam.0, chunk.started_at, chunk.ended_at);
    f.holds().create(&hold).await.unwrap();

    sweeper.sweep_at(now()).await.unwrap();
    assert!(f.is_active(cam.0, old).await);

    f.holds().delete(hold.id).await.unwrap();
    sweeper.sweep_at(now()).await.unwrap();
    assert!(!f.is_active(cam.0, old).await);
}

/// Time that was analysed but never recorded has nothing to outlive, once
/// footage of it can no longer be on its way.
#[tokio::test]
async fn activity_without_footage_is_swept() {
    let f = Fixture::new().await;
    let cam = f.camera().await;
    let sweeper = f.sweeper(Vec::new()).with_activity(f.activity());
    let (old, settling) = (now() - mins(30), now() - mins(5));
    f.active(cam.0, old).await;
    f.active(cam.0, settling).await;

    assert_eq!(sweeper.sweep_at(now()).await.unwrap().activity, 1);
    assert!(!f.is_active(cam.0, old).await);
    assert!(f.is_active(cam.0, settling).await);
}
