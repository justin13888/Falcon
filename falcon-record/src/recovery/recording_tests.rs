//! Recordings a crash cut short (#152): a recorder that dies at one exact
//! frame, and what recovery then makes of the recording's row.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{BroadcastEventBus, CameraId, RecordingId, ReplicaId};
use falcon_db::{
    CameraLeaseRepo as _, DbError, Pool, Recording, RecordingRepo, RecordingStatus,
    SqlxCameraLeaseRepo, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo, SqlxSegmentRepo,
};
use falcon_ingest::FrameStream;
use falcon_media::{
    ConcatSegmentMuxer, FrameKind, MediaFrame, MotionDecision, MotionGate, StreamError,
    StreamParameters, VideoCodec,
};
use falcon_storage::{OpendalStorage, SPOOL_SUBDIR, Spool, Storage};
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

fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        ..StreamParameters::default()
    }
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

    /// The same machine after a restart, beside others: a server of a new
    /// run, which is not known to be running until it says so.
    fn restarted(self) -> (Self, ReplicaId) {
        let me = ReplicaId::new();
        let machine = Self {
            chunks: self.chunks.with_writer(Some(me)),
            recordings: self.recordings.with_writer(Some(me)),
            ..self
        };
        (machine, me)
    }

    /// Another server on the same database, with a spool of its own.
    fn peer(&self) -> (Self, ReplicaId) {
        let peer = Self {
            pool: self.pool.clone(),
            camera: self.camera,
            backend: self.backend.clone(),
            spool: tempfile::tempdir().unwrap(),
            chunks: self.chunks.clone(),
            segments: self.segments.clone(),
            recordings: self.recordings.clone(),
        };
        peer.restarted()
    }

    fn recorder(&self, media: &Arc<ChunkStore>, dies_at: u64) -> Recorder {
        self.recorder_on(media, dies_at, Arc::new(self.recordings.clone()))
    }

    fn recorder_on(
        &self,
        media: &Arc<ChunkStore>,
        dies_at: u64,
        recordings: Arc<dyn RecordingRepo>,
    ) -> Recorder {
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
            recordings,
            Arc::new(BroadcastEventBus::new(64)),
        )
    }

    /// Record a session on `media` that dies at frame `at`, after it wrote
    /// `at / GOP` segments, less the one it was in.
    async fn dies_recording(&self, media: &Arc<ChunkStore>, at: u64) -> Recording {
        let recorder = self.recorder(media, at);
        let stream: FrameStream = Box::pin(futures::stream::iter(frames(100).into_iter().map(Ok)));
        let run = tokio::spawn(async move {
            recorder
                .run(params(), stream, CancellationToken::new())
                .await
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
        fail_abandoned_recordings(media, &self.recordings)
            .await
            .unwrap();
    }

    /// What a running server does every minute.
    async fn sweep(&self, media: &ChunkStore) {
        retry_unowned_chunks(media, &self.chunks, &self.segments)
            .await
            .unwrap();
        fail_abandoned_recordings(media, &self.recordings)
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

/// Sweeps as a running server does, the moment a recording's row is
/// committed and before its recorder is told, and before a row is ended.
struct SweptAtOnce {
    inner: SqlxRecordingRepo,
    media: Arc<ChunkStore>,
}

#[async_trait::async_trait]
impl RecordingRepo for SweptAtOnce {
    async fn start_as(
        &self,
        id: RecordingId,
        camera_id: CameraId,
        started_at: Timestamp,
    ) -> Result<Recording, DbError> {
        let started = self.inner.start_as(id, camera_id, started_at).await?;
        let ended = fail_abandoned_recordings(&self.media, &self.inner).await;
        assert_eq!(ended.unwrap(), 0, "a recording that had just begun");
        Ok(started)
    }
    async fn end(
        &self,
        id: RecordingId,
        ended_at: Timestamp,
        status: RecordingStatus,
    ) -> Result<(), DbError> {
        let ended = fail_abandoned_recordings(&self.media, &self.inner).await;
        assert_eq!(ended.unwrap(), 0, "a recording that was about to end");
        self.inner.end(id, ended_at, status).await
    }
    async fn set_init_key(&self, id: RecordingId, key: &str) -> Result<(), DbError> {
        self.inner.set_init_key(id, key).await
    }
    async fn get(&self, id: RecordingId) -> Result<Option<Recording>, DbError> {
        self.inner.get(id).await
    }
    async fn list_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Recording>, DbError> {
        self.inner.list_for_camera(camera_id, limit, offset).await
    }
    async fn list_abandoned(&self) -> Result<Vec<RecordingId>, DbError> {
        self.inner.list_abandoned().await
    }
    async fn fail_abandoned(&self, id: RecordingId) -> Result<bool, DbError> {
        self.inner.fail_abandoned(id).await
    }
}

/// A live session's recordings are never ended by its own server: not as
/// one begins, not at a rollover, and not as one is about to end.
#[tokio::test]
async fn a_live_sessions_recordings_are_left_alone_at_every_step() {
    let machine = Machine::new().await;
    let media = machine.process();
    let recordings = SweptAtOnce {
        inner: machine.recordings.clone(),
        media: media.clone(),
    };
    let recorder = machine.recorder_on(&media, u64::MAX, Arc::new(recordings));
    // The parameter sets change at the third keyframe.
    let mut frames = frames(20);
    for (n, sps) in [(0, 0x1e), (10, 0x1f)] {
        let sets = [0, 0, 0, 1, 0x67, 0x42, 0, sps, 0, 0, 0, 1, 0x68, 0xce];
        let mut payload = sets.to_vec();
        payload.extend_from_slice(&frames[n].payload);
        frames[n].payload = payload.into();
    }
    let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
    let last = recorder.run(params(), stream, CancellationToken::new());
    let last = last.await.unwrap();

    let all = machine.recordings.list_for_camera(machine.camera, 10, 0);
    let all = all.await.unwrap();
    assert_eq!((all.len(), all[0].id), (2, last), "it rolled over once");
    for recording in all {
        assert_eq!(recording.status, RecordingStatus::Completed);
        assert!(!media.is_recording(recording.id));
        // The frames came in a burst, so the last of them plays after the
        // recorder is done.
        let last = machine.segment_ends(&recording).await.into_iter().max();
        assert!(recording.ended_at >= last, "{recording:?} before {last:?}");
    }
}

/// A camera whose session panicked records again at once: the sweep ends
/// the first recording and leaves the second, whose session is waiting for
/// its next frame.
#[tokio::test]
async fn the_next_session_goes_on_while_the_one_that_panicked_is_ended() {
    use futures::StreamExt as _;

    let machine = Machine::new().await;
    let media = machine.process();
    let died = machine.dies_recording(&media, 12).await;
    let ends = machine.segment_ends(&died).await;

    let recorder = machine.recorder(&media, u64::MAX);
    let (reached, waiting) = tokio::sync::oneshot::channel();
    let mut reached = Some(reached);
    // Pulled again once every frame was recorded.
    let quiet = futures::stream::poll_fn(move |_| {
        if let Some(reached) = reached.take() {
            reached.send(()).unwrap();
        }
        std::task::Poll::Pending
    });
    let stream = futures::stream::iter(frames(12).into_iter().map(Ok)).chain(quiet);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let session = tokio::spawn(async move { recorder.run(params(), Box::pin(stream), stop).await });
    waiting.await.unwrap();

    machine.sweep(&media).await;
    machine.assert_failed_at(&died, ends[1]).await;
    let going = machine.latest().await;
    assert_ne!(going.id, died.id);
    assert_eq!(going.status, RecordingStatus::Active);

    cancel.cancel();
    session.await.unwrap().unwrap();
    let ended = machine.latest().await;
    assert_eq!(ended.status, RecordingStatus::Completed);
}

/// Beside others, a server that dies has its recording ended by any of
/// them once it counts as gone, though the chunk in its spool waits for it.
/// When its machine is back with less than was indexed, the end follows.
#[tokio::test]
async fn a_lost_servers_recording_is_ended_by_another_and_corrected_by_its_machine() {
    let (dead, writer) = Machine::new().await.restarted();
    let leases = SqlxCameraLeaseRepo::new(dead.pool.clone());
    let ttl = Duration::from_secs(60);
    leases.heartbeat(writer, None, ttl).await.unwrap();
    let recording = dead.dies_recording(&dead.process(), 12).await;
    let ends = dead.segment_ends(&recording).await;

    let (peer, _) = dead.peer();
    let media = peer.process();
    peer.boot(&media).await;
    peer.sweep(&media).await;
    let alive = peer.recordings.get(recording.id).await.unwrap();
    assert_eq!(alive.as_ref(), Some(&recording), "its lease has not ended");

    leases.leave(writer).await.unwrap();
    peer.sweep(&media).await;
    peer.assert_failed_at(&recording, ends[1]).await;
    let open = peer.chunks.list_open(1).await.unwrap().remove(0);

    let path = dead.spool.path().join(SPOOL_SUBDIR);
    let path = path.join(open.chunk.storage_key);
    let spooled = std::fs::read(&path).unwrap();
    std::fs::write(&path, &spooled[..spooled.len() - 1]).unwrap();
    let (back, _) = dead.restarted();
    back.boot(&back.process()).await;
    assert_eq!(back.segment_ends(&recording).await, ends[..1]);
    back.assert_failed_at(&recording, ends[0]).await;
}

/// A server that hung past its lease goes on writing: its recording is
/// never `failed` with a segment past its end, and ends as it says.
#[tokio::test]
async fn a_writer_taken_for_gone_has_the_last_word() {
    use futures::StreamExt as _;

    let (hung, _) = Machine::new().await.restarted();
    let (peer, _) = hung.peer();
    let media = hung.process();
    let recorder = hung.recorder(&media, u64::MAX);
    let (more, late) = futures::channel::mpsc::unbounded();
    let mut all = frames(22);
    let rest = all.split_off(12);
    let stream = futures::stream::iter(all).chain(late).map(Ok);
    let session = tokio::spawn(async move {
        recorder
            .run(params(), Box::pin(stream), CancellationToken::new())
            .await
    });
    let until_segments = async |count: usize| {
        loop {
            let recording = hung.recordings.list_for_camera(hung.camera, 1, 0).await;
            if let Some(recording) = recording.unwrap().pop() {
                let ends = hung.segment_ends(&recording).await;
                if ends.len() >= count {
                    break (recording, ends);
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (recording, ends) = until_segments(2).await;
    peer.sweep(&peer.process()).await;
    peer.assert_failed_at(&recording, ends[1]).await;

    for frame in rest {
        more.unbounded_send(frame).unwrap();
    }
    let (_, ends) = until_segments(4).await;
    peer.sweep(&peer.process()).await;
    peer.assert_failed_at(&recording, ends[3]).await;

    drop(more);
    session.await.unwrap().unwrap();
    let ended = hung.latest().await;
    assert_eq!(ended.id, recording.id);
    assert_eq!(ended.status, RecordingStatus::Completed);
}

/// A store that is not the database's keeps its chunks waiting, not the
/// recording: its row is the database's own.
#[tokio::test]
async fn a_recording_is_ended_though_its_store_is_not_verified() {
    let machine = Machine::new().await;
    let recording = machine.dies_recording(&machine.process(), 12).await;
    let ends = machine.segment_ends(&recording).await;
    let store = crate::test_helpers::foreign_store(&machine.backend).await;
    let identities = falcon_storage::StoreIdentities::new(vec![store]);
    let media = ChunkStore::clone(&machine.process()).with_identities(identities);
    let (chunks, segments) = (&machine.chunks, &machine.segments);
    recover_open_chunks(&media, chunks, segments)
        .await
        .unwrap_err();
    let ended = fail_abandoned_recordings(&media, &machine.recordings).await;
    assert_eq!(ended.unwrap(), 1);
    machine.assert_failed_at(&recording, ends[1]).await;
}

/// Retention may have deleted what was recorded between a chunk it kept and
/// the one a crash lost. The recording still went on until that one began.
#[tokio::test]
async fn a_lost_chunk_moves_the_end_back_to_its_own_start_at_most() {
    let machine = Machine::new().await;
    let recording = machine.dies_recording(&machine.process(), 12).await;
    let ends = machine.segment_ends(&recording).await;
    let kept = machine.chunks.list_open(1).await.unwrap().remove(0).chunk;
    let hours_later = ends[1] + SignedDuration::from_hours(3);
    let lost = falcon_db::Chunk {
        storage_key: kept.storage_key.replace("chunk-00000000", "chunk-00000180"),
        started_at: hours_later,
        ended_at: hours_later,
        ..kept
    };
    machine.chunks.open(&lost).await.unwrap();
    let segments = machine
        .segments
        .list_for_recording(recording.id, 1, 0)
        .await;
    let segment = falcon_db::Segment {
        id: falcon_core::SegmentId::new(),
        sequence: 9_000,
        started_at: hours_later,
        storage_key: lost.storage_key.clone(),
        byte_offset: 0,
        ..segments.unwrap().remove(0)
    };
    machine.segments.insert(&segment).await.unwrap();
    let media = machine.process();
    let ended = fail_abandoned_recordings(&media, &machine.recordings).await;
    assert_eq!(ended.unwrap(), 1);
    let end = fragment_end(segment.started_at, segment.duration_seconds);
    machine.assert_failed_at(&recording, end).await;

    machine.boot(&media).await;
    assert_eq!(machine.chunks.get(&lost.storage_key).await.unwrap(), None);
    assert_eq!(machine.segment_ends(&recording).await, ends);
    machine.assert_failed_at(&recording, hours_later).await;
}

/// One recording that cannot be ended is left for the next pass, and the
/// others are ended.
#[tokio::test]
async fn a_recording_that_cannot_be_ended_does_not_keep_the_others() {
    let (stuck, next, ended_since) = (RecordingId::new(), RecordingId::new(), RecordingId::new());
    let mut recordings = falcon_db::MockRecordingRepo::new();
    recordings
        .expect_list_abandoned()
        .returning(move || Ok(vec![stuck, next, ended_since]));
    recordings
        .expect_fail_abandoned()
        .times(3)
        .returning(move |id| match id {
            id if id == stuck => Err(DbError::NotFound {
                entity: "recording",
                id: id.to_string(),
            }),
            id => Ok(id == next),
        });
    let machine = Machine::new().await;
    let ended = fail_abandoned_recordings(&machine.process(), &recordings).await;
    assert_eq!(ended.unwrap(), 1);
}
