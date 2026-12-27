//! Recordings a crash cut short (#152): a recorder that dies at one exact
//! frame, and what recovery then makes of the recording's row.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{BroadcastEventBus, CameraId};
use falcon_db::{
    Pool, Recording, RecordingRepo, RecordingStatus, SqlxCameraRepo, SqlxChunkRepo,
    SqlxRecordingRepo, SqlxSegmentRepo,
};
use falcon_ingest::FrameStream;
use falcon_media::{
    ConcatSegmentMuxer, FrameKind, MediaFrame, MotionDecision, MotionGate, StreamError,
    StreamParameters, VideoCodec,
};
use falcon_storage::{OpendalStorage, SPOOL_SUBDIR, Spool, Storage};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::recorder::{Recorder, RecorderConfig};
use crate::test_helpers::insert_camera;

/// Frames are 100 ms apart, every fifth a keyframe that cuts a segment.
const FRAME: Duration = Duration::from_millis(100);
const GOP: u64 = 5;

fn frames(count: u64) -> Vec<MediaFrame> {
    let base = Timestamp::now();
    let frame = |n: u64| {
        let pts = FRAME * u32::try_from(n).unwrap();
        let is_keyframe = n.is_multiple_of(GOP);
        let nal = if is_keyframe { 0x65 } else { 0x41 };
        MediaFrame {
            payload: Bytes::from(vec![0, 0, 0, 1, nal, 0x88]),
            kind: FrameKind::Video(VideoCodec::H264),
            pts,
            dts: pts,
            is_keyframe,
            received_at: base + SignedDuration::try_from(pts).unwrap(),
        }
    };
    (0..count).map(frame).collect()
}

/// Kills the recorder at its frame `at`, counted over every session.
struct DiesAt {
    at: u64,
    seen: AtomicU64,
}

#[async_trait::async_trait]
impl MotionGate for DiesAt {
    #[allow(clippy::panic)]
    async fn decide(&self, _frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        if self.seen.fetch_add(1, Ordering::SeqCst) == self.at {
            panic!("killed");
        }
        Ok(MotionDecision::Record)
    }
    fn name(&self) -> &'static str {
        "dies_at"
    }
}

/// One machine: a database, a store, and a spool that outlives a process.
struct Machine {
    pool: Pool,
    camera: CameraId,
    backend: Arc<dyn Storage>,
    spool: tempfile::TempDir,
    chunks: SqlxChunkRepo,
    segments: SqlxSegmentRepo,
    recordings: SqlxRecordingRepo,
}

impl Machine {
    async fn new() -> Self {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let camera = CameraId::new();
        insert_camera(&SqlxCameraRepo::new(pool.clone()), camera).await;
        Self {
            camera,
            backend: Arc::new(OpendalStorage::memory().unwrap()),
            spool: tempfile::tempdir().unwrap(),
            chunks: SqlxChunkRepo::new(pool.clone()),
            segments: SqlxSegmentRepo::new(pool.clone()),
            recordings: SqlxRecordingRepo::new(pool.clone()),
            pool,
        }
    }

    /// The store as a new process opens it: over the same spool, with no
    /// writer known.
    fn process(&self) -> Arc<ChunkStore> {
        let spool = Spool::dir(self.spool.path());
        Arc::new(ChunkStore::new(self.backend.clone(), spool))
    }

    fn recorder(&self, media: &Arc<ChunkStore>, dies_at: u64) -> Recorder {
        let gate = DiesAt {
            at: dies_at,
            seen: AtomicU64::new(0),
        };
        Recorder::new(
            RecorderConfig {
                target_segment_duration: FRAME,
                ..RecorderConfig::defaults_for_camera(self.camera)
            },
            media.clone(),
            Arc::new(ConcatSegmentMuxer),
            Arc::new(gate),
            Arc::new(self.segments.clone()),
            Arc::new(self.chunks.clone()),
            Arc::new(self.recordings.clone()),
            Arc::new(BroadcastEventBus::new(64)),
        )
    }

    /// Record a session on `media` that dies at frame `at`, after it wrote
    /// `at / GOP` segments, less the one it was in.
    async fn dies_recording(&self, media: &Arc<ChunkStore>, at: u64) -> Recording {
        let recorder = self.recorder(media, at);
        let stream: FrameStream = Box::pin(futures::stream::iter(frames(100).into_iter().map(Ok)));
        let run = tokio::spawn(async move {
            let params = StreamParameters {
                video_codec: Some(VideoCodec::H264),
                ..StreamParameters::default()
            };
            recorder.run(params, stream, CancellationToken::new()).await
        });
        assert!(run.await.unwrap_err().is_panic());
        let recording = self.latest().await;
        assert_eq!(recording.status, RecordingStatus::Active);
        assert_eq!(recording.ended_at, None);
        recording
    }

    async fn latest(&self) -> Recording {
        let mut newest = self.recordings.list_for_camera(self.camera, 1, 0).await;
        newest.as_mut().unwrap().remove(0)
    }

    async fn segment_ends(&self, recording: &Recording) -> Vec<Timestamp> {
        let segments = self.segments.list_for_recording(recording.id, 100, 0).await;
        let end = |s: &falcon_db::Segment| fragment_end(s.started_at, s.duration_seconds);
        segments.unwrap().iter().map(end).collect()
    }

    /// What a server does as it boots.
    async fn boot(&self, media: &ChunkStore) {
        recover_open_chunks(media, &self.chunks, &self.segments)
            .await
            .unwrap();
    }

    /// What a running server does every minute.
    async fn sweep(&self, media: &ChunkStore) {
        retry_unowned_chunks(media, &self.chunks, &self.segments)
            .await
            .unwrap();
    }

    async fn assert_failed_at(&self, recording: &Recording, ended_at: Timestamp) {
        let now = self.recordings.get(recording.id).await.unwrap().unwrap();
        assert_eq!(now.status, RecordingStatus::Failed);
        assert_eq!(now.ended_at, Some(ended_at));
    }
}

/// A server killed before its recording's first segment, or after its
/// second, ends the recording as it boots: at its start, or where its last
/// segment ends. The segments' chunk is still open then.
#[tokio::test]
async fn a_recording_its_server_died_making_ends_failed_at_boot() {
    for (dies_at, segments) in [(0, 0), (3, 0), (12, 2)] {
        let machine = Machine::new().await;
        let recording = machine.dies_recording(&machine.process(), dies_at).await;
        let ends = machine.segment_ends(&recording).await;
        assert_eq!(ends.len(), segments, "killed at frame {dies_at}");

        machine.boot(&machine.process()).await;
        let expected = ends.last().copied().unwrap_or(recording.started_at);
        machine.assert_failed_at(&recording, expected).await;
    }
}

/// The recording ends with the last segment that survived the crash, not
/// with one whose bytes the spool lost.
#[tokio::test]
async fn a_recording_ends_with_the_last_segment_recovery_kept() {
    let machine = Machine::new().await;
    let recording = machine.dies_recording(&machine.process(), 12).await;
    let ends = machine.segment_ends(&recording).await;
    let open = machine.chunks.list_open(1).await.unwrap().remove(0);
    let path = machine.spool.path().join(SPOOL_SUBDIR);
    let path = path.join(open.chunk.storage_key);
    let spooled = std::fs::read(&path).unwrap();
    std::fs::write(&path, &spooled[..spooled.len() - 1]).unwrap();

    machine.boot(&machine.process()).await;
    assert_eq!(machine.segment_ends(&recording).await, ends[..1]);
    machine.assert_failed_at(&recording, ends[0]).await;
}

/// A session that panics leaves its server running: the next sweep ends
/// its recording.
#[tokio::test]
async fn a_recording_whose_session_panicked_ends_failed_at_the_next_sweep() {
    for dies_at in [0, 12] {
        let machine = Machine::new().await;
        let media = machine.process();
        let recording = machine.dies_recording(&media, dies_at).await;
        let ends = machine.segment_ends(&recording).await;

        machine.sweep(&media).await;
        let expected = ends.last().copied().unwrap_or(recording.started_at);
        machine.assert_failed_at(&recording, expected).await;
    }
}
