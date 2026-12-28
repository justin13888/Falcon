//! The disks a recorder writes to fill up or turn read-only, and recover.

use std::sync::atomic::{AtomicU64, Ordering};

use falcon_core::HealthStatus;
use futures::StreamExt as _;

use super::*;

/// A recorder over `media` and a database, and what it did.
struct Rig {
    camera_id: CameraId,
    pool: Pool,
    media: Arc<ChunkStore>,
    segments: Arc<dyn SegmentRepo>,
    chunks: Arc<dyn ChunkRepo>,
    recordings: Arc<dyn RecordingRepo>,
    recorder: Recorder,
    events: falcon_core::EventStream,
}

impl Rig {
    async fn new(spool: Spool) -> Self {
        Self::over(Arc::new(OpendalStorage::memory().unwrap()), spool).await
    }

    async fn over(storage: Arc<dyn Storage>, spool: Spool) -> Self {
        let camera_id = CameraId::new();
        let (pool, _) = setup(camera_id).await;
        let media = Arc::new(ChunkStore::new(storage, spool));
        let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
        let chunks = chunk_repo(&pool);
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(1_024));
        let events = bus.subscribe();
        let recorder = Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(20),
                max_segment_duration: Duration::from_millis(100),
                ..RecorderConfig::defaults_for_camera(camera_id)
            },
            media.clone(),
            Arc::new(ConcatSegmentMuxer),
            Arc::new(AlwaysRecord),
            segments.clone(),
            chunks.clone(),
            recordings.clone(),
            bus.clone(),
        )
        .with_storage_health(Arc::new(HealthSignal::new("storage:writes", bus)));
        Self {
            camera_id,
            pool,
            media,
            segments,
            chunks,
            recordings,
            recorder,
            events,
        }
    }

    /// One session of 200 ms; whether it was recorded to its end.
    async fn session(&self) -> bool {
        let ingest = SyntheticCameraIngest::new(self.camera_id)
            .with_frame_interval(Duration::from_millis(2))
            .with_keyframe_every(10)
            .with_total_frames(100);
        let (params, stream) = ingest.start().await.unwrap();
        let cancel = CancellationToken::new();
        self.recorder.run(params, stream, cancel).await.is_ok()
    }

    /// Every segment the database names, all of them readable.
    async fn playable(&self) -> usize {
        let mut segments = Vec::new();
        for recording in self.all_recordings().await {
            let of = self.segments.list_for_recording(recording.id, u32::MAX, 0);
            segments.extend(of.await.unwrap());
        }
        for segment in &segments {
            assert!(!read_segment(&self.media, segment).await.is_empty());
        }
        segments.len()
    }

    async fn all_recordings(&self) -> Vec<Recording> {
        let all = self.recordings.list_for_camera(self.camera_id, u32::MAX, 0);
        all.await.unwrap()
    }

    /// What `storage:writes` was said to be since this was last asked.
    fn told(&mut self) -> Vec<HealthStatus> {
        let mut told = Vec::new();
        while let Some(Some(event)) = futures::FutureExt::now_or_never(self.events.next()) {
            if let EventPayload::SystemHealth(health) = event.payload {
                told.push(health.status);
            }
        }
        told
    }
}

/// A chunk leaves the spool by being stored, so one that a full spool kept
/// from being stored kept it full: no camera recorded again until somebody
/// made room by hand.
#[tokio::test]
async fn a_full_spool_empties_itself_into_the_store() {
    let mut rig = Rig::new(Spool::memory_with_room(Arc::new(AtomicU64::new(0)))).await;
    assert!(!rig.session().await, "no room for one segment");
    assert_eq!(rig.playable().await, 0);
    assert_eq!(rig.told(), [HealthStatus::Degraded]);

    let segment = {
        let whole = Rig::new(Spool::memory()).await;
        assert!(whole.session().await);
        let recording = whole.all_recordings().await[0].id;
        let of = whole.segments.list_for_recording(recording, 1, 0);
        of.await.unwrap()[0].size_bytes
    };
    // Room for four segments, and not for what a chunk is sealed with.
    let room = Arc::new(AtomicU64::new(segment * 4 + 10));
    let mut rig = Rig::new(Spool::memory_with_room(room.clone())).await;
    assert!(!rig.session().await);
    assert_eq!(rig.told(), [HealthStatus::Degraded]);
    assert_eq!(rig.playable().await, 4);
    assert!(rig.media.spooled().await.unwrap().is_empty());
    assert!(rig.chunks.list_open(10).await.unwrap().is_empty());
    assert_eq!(
        rig.all_recordings().await[0].status,
        RecordingStatus::Failed
    );

    room.store(u64::MAX, Ordering::Relaxed);
    assert!(rig.session().await, "there is room again");
    assert_eq!(rig.told(), [HealthStatus::Up]);
    assert!(rig.playable().await > 8);
}

/// Footage already recorded plays while the database is full, and what was
/// being written then is stored once there is room.
#[tokio::test]
async fn a_full_database_loses_nothing_it_had_taken() {
    let rig = Rig::new(Spool::memory()).await;
    assert!(rig.session().await);
    let before = rig.playable().await;

    rig.pool.set_full_for_tests(true).await.unwrap();
    let mut refused = 0;
    for _ in 0..40 {
        refused += u32::from(!rig.session().await);
        if refused == 2 {
            break;
        }
    }
    assert_eq!(refused, 2, "the database never filled");
    let during = rig.playable().await;
    assert!(during >= before);

    rig.pool.set_full_for_tests(false).await.unwrap();
    assert!(rig.session().await, "there is room again");
    let (media, chunks, segments) = (&rig.media, &*rig.chunks, &*rig.segments);
    crate::retry_unowned_chunks(media, chunks, segments)
        .await
        .unwrap();
    assert!(rig.chunks.list_open(10).await.unwrap().is_empty());
    assert!(rig.media.spooled().await.unwrap().is_empty());
    assert!(rig.playable().await > during);
}

/// A failing disk is often remounted read-only. What it holds still plays,
/// what was recorded meanwhile waits in the spool, playable too, and is
/// stored once the disk takes writes again.
#[tokio::test]
async fn a_read_only_store_loses_nothing_it_was_to_be_given() {
    let disk = Arc::new(CountingStorage::new());
    let mut rig = Rig::over(disk.clone(), Spool::memory()).await;
    assert!(rig.session().await);
    let before = rig.playable().await;
    assert!(before > 0);
    rig.told();

    // While a camera records, so that its recording has begun.
    let turned = async {
        while rig.media.spooled().await.unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        disk.read_only.store(true, Ordering::SeqCst);
    };
    let (recorded, ()) = tokio::join!(rig.session(), turned);
    assert!(!recorded, "a chunk could not be stored");
    assert_eq!(rig.told(), [HealthStatus::Degraded]);
    let during = rig.playable().await;
    assert!(during > before, "{during} of {before}");
    assert_eq!(rig.chunks.list_open(10).await.unwrap().len(), 1);

    assert!(!rig.session().await, "nor can another recording begin");
    assert_eq!(rig.playable().await, during);
    assert_eq!(rig.told(), [], "it was said once");

    disk.read_only.store(false, Ordering::SeqCst);
    let (media, chunks, segments) = (&rig.media, &*rig.chunks, &*rig.segments);
    crate::retry_unowned_chunks(media, chunks, segments)
        .await
        .unwrap();
    assert!(rig.chunks.list_open(10).await.unwrap().is_empty());
    assert!(rig.media.spooled().await.unwrap().is_empty());
    assert_eq!(rig.playable().await, during);
    assert!(rig.session().await, "it takes writes again");
    assert_eq!(rig.told(), [HealthStatus::Up]);
}
