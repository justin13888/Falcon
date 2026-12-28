mod clock;
mod full_disks;
mod opening;

use std::time::Duration;

use falcon_core::{BroadcastEventBus, RecordingCursors};
use falcon_db::{
    CameraRepo, ChunkState, Pool, SqlxCameraRepo, SqlxChunkRepo, SqlxRecordingRepo, SqlxSegmentRepo,
};
use falcon_storage::{FragmentRange, OpendalStorage, Spool, Storage};
use tokio_util::sync::CancellationToken;

use super::*;
use bytes::Bytes;
use falcon_core::{CameraId, EventPayload};
use falcon_db::{Recording, Segment};
use falcon_ingest::{CameraIngest, SyntheticCameraIngest};
use falcon_media::AlwaysRecord;
use falcon_media::ConcatSegmentMuxer;
use falcon_media::MediaFrame;
use falcon_media::VideoCodec;
use falcon_storage::StorageKey;

/// The chunk repository over `pool`.
fn chunk_repo(pool: &Pool) -> Arc<dyn ChunkRepo> {
    Arc::new(SqlxChunkRepo::new(pool.clone()))
}

/// One fragment's bytes, read back through its index row.
async fn read_segment(media: &ChunkStore, seg: &Segment) -> Bytes {
    media
        .read_fragment(
            &StorageKey::new(seg.storage_key.clone()).unwrap(),
            seg.camera_id,
            FragmentRange {
                offset: seg.byte_offset,
                len: seg.size_bytes,
            },
        )
        .await
        .unwrap()
}

async fn setup(camera_id: CameraId) -> (Pool, Arc<ChunkStore>) {
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let cams = SqlxCameraRepo::new(pool.clone());
    let cam = falcon_db::Camera {
        id: camera_id,
        name: "c".into(),
        url: "synthetic://".into(),
        transport: "tcp".into(),
        state: falcon_core::CameraState::Healthy,
        state_detail: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    cams.create(&cam).await.unwrap();
    let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    (pool, Arc::new(ChunkStore::new(storage, Spool::memory())))
}

/// The end-to-end guarantee the linkage rests on: the id an analyzer
/// reads from the cursor mid-segment is the id the recorder later
/// writes that segment's row under. If these ever diverged, every
/// stamped event would point at a segment that does not exist.
#[tokio::test]
async fn a_segment_lands_under_the_id_the_cursor_published_while_it_buffered() {
    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;

    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(60),
        max_segment_duration: Duration::from_millis(200),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let cursors = RecordingCursors::new();
    let recorder = Recorder::new(
        cfg,
        storage,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunk_repo(&pool),
        recordings,
        Arc::new(BroadcastEventBus::new(32)),
    )
    .with_cursors(cursors.clone());

    // Sample the cursor while the recorder runs, exactly as an analyzer
    // would: every observation must correspond to a segment that is
    // written by the time the recording ends.
    let observer = cursors.clone();
    let sampling = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..60 {
            if let Some(pos) = observer.get(camera_id) {
                if seen.last() != Some(&pos.segment_id) {
                    seen.push(pos.segment_id);
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        seen
    });

    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(2))
        .with_keyframe_every(10)
        .with_total_frames(120);
    let (params, stream) = ingest.start().await.unwrap();
    let rid = recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let observed = sampling.await.unwrap();
    let written: std::collections::HashSet<_> = segments
        .list_for_recording(rid, u32::MAX, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();

    assert!(!written.is_empty(), "recorder wrote no segments");
    assert!(
        observed.len() > 1,
        "cursor never advanced; the sampler saw {} position(s)",
        observed.len()
    );
    // Every observation except possibly the last names a written
    // segment: the final published id belongs to the segment that was
    // still accumulating when the stream ended and may never be cut.
    let resolvable = observed.iter().filter(|id| written.contains(id)).count();
    assert!(
        resolvable >= observed.len() - 1,
        "observed {observed:?} but only {resolvable} resolve to written segments {written:?}"
    );
}

/// The cursor must stop reporting once the recording ends, so events
/// analyzed afterwards are unlinked rather than attributed to footage
/// nothing is writing any more.
#[tokio::test]
async fn the_cursor_is_cleared_when_the_recording_ends() {
    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let cursors = RecordingCursors::new();
    let recorder = Recorder::new(
        RecorderConfig::defaults_for_camera(camera_id),
        storage,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        Arc::new(SqlxSegmentRepo::new(pool.clone())),
        chunk_repo(&pool),
        Arc::new(SqlxRecordingRepo::new(pool)),
        Arc::new(BroadcastEventBus::new(32)),
    )
    .with_cursors(cursors.clone());

    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(1))
        .with_keyframe_every(5)
        .with_total_frames(20);
    let (params, stream) = ingest.start().await.unwrap();
    recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        cursors.get(camera_id),
        None,
        "a finished recording must not keep claiming a position"
    );
}

/// A backend that counts writes: each `put` is one durability point (a
/// file fsync plus a directory fsync on the filesystem backend). It refuses
/// them, and deletions, while it is `read_only`.
struct CountingStorage {
    inner: OpendalStorage,
    puts: std::sync::atomic::AtomicUsize,
    read_only: std::sync::atomic::AtomicBool,
}

impl CountingStorage {
    fn new() -> Self {
        Self {
            inner: OpendalStorage::memory().unwrap(),
            puts: Default::default(),
            read_only: Default::default(),
        }
    }

    /// What a disk that was remounted read-only answers a change with.
    fn writable(&self) -> Result<(), falcon_storage::StorageError> {
        if !self.read_only.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        Err(falcon_storage::StorageError::Backend {
            backend: self.name().into(),
            source: falcon_storage::BackendError::Io(std::io::Error::from(
                std::io::ErrorKind::ReadOnlyFilesystem,
            )),
        })
    }
}

#[async_trait::async_trait]
impl Storage for CountingStorage {
    fn name(&self) -> &str {
        "counting"
    }
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: falcon_storage::ContentType,
    ) -> Result<(), falcon_storage::StorageError> {
        self.puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.writable()?;
        self.inner.put(key, body, content_type).await
    }
    async fn get(&self, key: &StorageKey) -> Result<Bytes, falcon_storage::StorageError> {
        self.inner.get(key).await
    }
    async fn get_range(
        &self,
        key: &StorageKey,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, falcon_storage::StorageError> {
        self.inner.get_range(key, offset, len).await
    }
    async fn delete(&self, key: &StorageKey) -> Result<(), falcon_storage::StorageError> {
        self.writable()?;
        self.inner.delete(key).await
    }
    async fn head(
        &self,
        key: &StorageKey,
    ) -> Result<Option<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
        self.inner.head(key).await
    }
    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<falcon_storage::ObjectMetadata>, falcon_storage::StorageError> {
        self.inner.list(prefix, after, limit).await
    }
}

/// The write budget adr/0036 records: a recording costs one backend
/// write per chunk (plus its init segment), not one per segment. At the
/// shipped 2 s segments and 60 s chunks that is 1 durable write per
/// minute of footage per camera where it was 30. Scaled down here to
/// 40 ms segments in 200 ms chunks, the ratio is the same shape: several
/// fragments per chunk, each chunk sealed once it holds a chunk's media,
/// and every fragment read back from its chunk by its index row.
#[tokio::test]
async fn a_recording_costs_one_write_per_chunk_not_per_segment() {
    let camera_id = CameraId::new();
    let (pool, _) = setup(camera_id).await;
    let backend = Arc::new(CountingStorage::new());
    let media = Arc::new(ChunkStore::new(backend.clone(), Spool::memory()));
    let chunk_duration = Duration::from_millis(200);
    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(40),
        max_segment_duration: Duration::from_millis(200),
        chunk_duration,
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let chunks = chunk_repo(&pool);
    let recorder = Recorder::new(
        cfg,
        media.clone(),
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunks.clone(),
        Arc::new(SqlxRecordingRepo::new(pool.clone())),
        Arc::new(BroadcastEventBus::new(64)),
    );
    // 2 s of media: 10 ms frames, a keyframe every 40 ms.
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(10))
        .with_keyframe_every(4)
        .with_total_frames(200);
    let (params, stream) = ingest.start().await.unwrap();
    let rid = recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
    let mut by_chunk: std::collections::BTreeMap<String, Vec<&Segment>> =
        std::collections::BTreeMap::new();
    for s in &segs {
        by_chunk.entry(s.storage_key.clone()).or_default().push(s);
    }
    assert!(by_chunk.len() >= 2, "{} chunks", by_chunk.len());
    assert!(
        segs.len() >= 2 * by_chunk.len(),
        "{} segments in {} chunks: a chunk holds several fragments",
        segs.len(),
        by_chunk.len()
    );
    assert_eq!(
        backend.puts.load(std::sync::atomic::Ordering::SeqCst),
        by_chunk.len() + 1,
        "one write per chunk plus the init segment"
    );

    let last = by_chunk.keys().next_back().cloned().unwrap();
    for (key, fragments) in &by_chunk {
        let chunk = chunks.get(key).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Sealed);
        // The fragments tile the sealed object, in order, from 0.
        let mut offset = 0;
        for s in fragments {
            assert_eq!(s.byte_offset, offset, "{key} has a gap");
            offset += s.size_bytes;
            assert!(!read_segment(&media, s).await.is_empty());
        }
        // After them comes the chunk's index, in the same write, which gives
        // back the rows (adr/0087).
        assert!(chunk.size_bytes > offset);
        let stored = StorageKey::new(key.clone()).unwrap();
        let index = media.read_index(&stored, camera_id, chunk.size_bytes).await;
        let index = index.unwrap().expect("a sealed chunk has an index");
        let indexed =
            crate::footage_of_index(&stored, camera_id, chunk.size_bytes, &index).unwrap();
        let rows: Vec<Segment> = fragments.iter().map(|s| (*s).clone()).collect();
        assert_eq!(indexed.segments, rows);
        assert_eq!(indexed.chunk.ended_at, chunk.ended_at);
        let recording = chunks.footage(key).await.unwrap().unwrap().recording;
        assert!(recording.init_storage_key.is_some());
        assert_eq!(indexed.recording.id, recording.id);
        assert_eq!(indexed.recording.started_at, recording.started_at);
        assert_eq!(
            indexed.recording.init_storage_key,
            recording.init_storage_key
        );
        // Every chunk but the recording's tail holds a full chunk.
        let held: f64 = fragments.iter().map(|s| s.duration_seconds).sum();
        if *key != last {
            assert!(
                held >= chunk_duration.as_secs_f64() - 1e-6,
                "{key} sealed early at {held}s"
            );
        }
    }
    assert!(
        media.spooled().await.unwrap().is_empty(),
        "a finished recording leaves nothing in the spool"
    );
}

#[tokio::test]
async fn synthetic_pipeline_writes_segments() {
    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;

    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(60),
        max_segment_duration: Duration::from_millis(200),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let muxer: Arc<dyn SegmentMuxer> = Arc::new(ConcatSegmentMuxer);
    let motion: Arc<dyn MotionGate> = Arc::new(AlwaysRecord);
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(32));
    let recorder = Recorder::new(
        cfg,
        storage.clone(),
        muxer.clone(),
        motion,
        segments.clone(),
        chunk_repo(&pool),
        recordings,
        bus,
    );

    // Synthetic: 120 frames, keyframe every 10 (i.e. every ~20ms at the
    // 2ms interval), so several 60ms target segments are cut.
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(2))
        .with_keyframe_every(10)
        .with_total_frames(120);
    let (params, stream) = ingest.start().await.unwrap();
    assert!(matches!(params.video_codec, Some(VideoCodec::H264)));

    let cancel = CancellationToken::new();
    let rid = recorder.run(params, stream, cancel).await.unwrap();
    let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
    assert!(!segs.is_empty(), "should have written at least one segment");
    for s in &segs {
        // Each segment should be non-empty in the storage backend.
        let got = read_segment(&storage, s).await;
        assert!(!got.is_empty());
    }
}

/// adr/0067: the hole a reconnect leaves between two recordings is one
/// gap, and consecutive segments of one recording leave none.
#[tokio::test]
async fn a_reconnect_is_one_gap_in_the_measured_footage() {
    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let stats = falcon_core::CameraStats::new();
    let recorder = Recorder::new(
        RecorderConfig {
            target_segment_duration: Duration::from_millis(100),
            ..RecorderConfig::defaults_for_camera(camera_id)
        },
        storage,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        Arc::new(SqlxSegmentRepo::new(pool.clone())),
        chunk_repo(&pool),
        Arc::new(SqlxRecordingRepo::new(pool.clone())),
        Arc::new(BroadcastEventBus::new(32)),
    )
    .with_meter(stats.track(camera_id));
    // Two sessions of 1 s each, the second starting a minute after the
    // first did and ending now.
    let start = Timestamp::now() - jiff::SignedDuration::from_secs(61);
    for session in [0i64, 60_000] {
        let frames = (0..20i64).map(move |i| {
            let pts = Duration::from_millis(i.unsigned_abs() * 50);
            Ok(MediaFrame {
                payload: Bytes::from_static(b"x"),
                kind: FrameKind::Video(VideoCodec::H264),
                pts,
                dts: pts,
                is_keyframe: i % 2 == 0,
                received_at: start + jiff::SignedDuration::from_millis(session + i * 50),
            })
        });
        let stream: FrameStream = Box::pin(futures::stream::iter(frames));
        recorder
            .run(
                StreamParameters::default(),
                stream,
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let gaps = stats.snapshot(camera_id).unwrap().gaps;
    assert_eq!((gaps.count, gaps.open), (1, false));
    let length = gaps.total.as_secs_f64();
    assert!((length - 59.0).abs() < 0.2, "{length}");
}

/// A mid-stream SPS change rolls over to a fresh recording — two recording
/// rows, each with its own init segment key, segment sequences restarting at
/// 0, and every segment's bytes present in storage. An identical SPS/PPS
/// re-send on the second keyframe must NOT roll over.
#[tokio::test]
async fn sps_change_rolls_over_to_new_recording() {
    use falcon_media::Mp4SegmentMuxer;

    fn nal_header(unit_type: u8) -> u8 {
        0x60 | (unit_type & 0x1f)
    }
    fn annexb(nals: &[&[u8]]) -> Bytes {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(nal);
        }
        Bytes::from(out)
    }
    fn frame(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload,
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe,
            received_at: Timestamp::now(),
        }
    }

    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let sps_a: &[u8] = &[nal_header(7), 0x42, 0x00, 0x1f];
    let sps_b: &[u8] = &[nal_header(7), 0x64, 0x00, 0x28];
    let pps: &[u8] = &[nal_header(8), 0xce, 0x3c, 0x80];
    let idr: &[u8] = &[nal_header(5), 0x88, 0x84, 0x00];
    let slice: &[u8] = &[nal_header(1), 0x9a, 0x00];

    // Keyframes every 100ms; the SPS flips from A to B at t=300ms; the
    // t=100ms keyframe re-sends config A identically (no rollover).
    let frames = vec![
        frame(annexb(&[sps_a, pps, idr]), true, 0),
        frame(annexb(&[slice]), false, 50),
        frame(annexb(&[sps_a, pps, idr]), true, 100),
        frame(annexb(&[slice]), false, 150),
        frame(annexb(&[sps_b, pps, idr]), true, 300),
        frame(annexb(&[slice]), false, 350),
        frame(annexb(&[sps_b, pps, idr]), true, 400),
        frame(annexb(&[slice]), false, 450),
    ];
    let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));

    let params = StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(&[sps_a])],
        pps: vec![annexb(&[pps])],
        ..StreamParameters::default()
    };

    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(80),
        max_segment_duration: Duration::from_millis(500),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let recorder = Recorder::new(
        cfg,
        storage.clone(),
        Arc::new(Mp4SegmentMuxer::new()),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunk_repo(&pool),
        recordings.clone(),
        bus,
    );

    let last_rid = recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let all = recordings
        .list_for_camera(camera_id, u32::MAX, 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 2, "exactly one rollover: two recordings");
    let first = all.iter().find(|r| r.id != last_rid).unwrap();
    let second = all.iter().find(|r| r.id == last_rid).unwrap();

    // Each recording owns a distinct init segment.
    let init_a = first.init_storage_key.clone().expect("first init key");
    let init_b = second.init_storage_key.clone().expect("second init key");
    assert_ne!(init_a, init_b);
    for key in [&init_a, &init_b] {
        let got = storage
            .get_object(&StorageKey::new(key.clone()).unwrap(), camera_id)
            .await
            .unwrap();
        assert!(!got.is_empty(), "init {key} must have bytes");
    }

    // Both recordings hold segments; sequences restart at 0. A chunk
    // never spans a rollover, and both recordings' chunks end sealed.
    let chunks = chunk_repo(&pool);
    let mut chunk_owner = std::collections::HashMap::new();
    for rid in [first.id, second.id] {
        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        assert!(!segs.is_empty(), "recording {rid} must have segments");
        assert_eq!(segs.iter().map(|s| s.sequence).min(), Some(0));
        for s in &segs {
            let got = read_segment(&storage, s).await;
            assert!(!got.is_empty());
            assert_eq!(
                *chunk_owner.entry(s.storage_key.clone()).or_insert(rid),
                rid,
                "chunk {} spans a rollover",
                s.storage_key
            );
            let chunk = chunks.get(&s.storage_key).await.unwrap().unwrap();
            assert_eq!(chunk.state, ChunkState::Sealed);
        }
    }
}

/// Rollover start-failure must not falsify history: the old recording
/// was honestly ended `Completed` before `RecordingRepo::start` failed,
/// and `run`'s finalization must NOT re-end it `Failed` — a completed
/// recording's rows and playback would otherwise be misreported over a
/// transient DB error that struck a *different* operation.
#[tokio::test]
async fn rollover_start_failure_preserves_completed_status() {
    fn nal_header(unit_type: u8) -> u8 {
        0x60 | (unit_type & 0x1f)
    }
    fn annexb(nals: &[&[u8]]) -> Bytes {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(nal);
        }
        Bytes::from(out)
    }
    fn frame(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload,
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe,
            received_at: Timestamp::now(),
        }
    }

    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let sps_a: &[u8] = &[nal_header(7), 0x42, 0x00, 0x1f];
    let sps_b: &[u8] = &[nal_header(7), 0x64, 0x00, 0x28];
    let pps: &[u8] = &[nal_header(8), 0xce, 0x3c, 0x80];
    let idr: &[u8] = &[nal_header(5), 0x88, 0x84, 0x00];

    // SPS flips at t=300 → rollover; the second `start` fails.
    let frames = vec![
        frame(annexb(&[sps_a, pps, idr]), true, 0),
        frame(annexb(&[sps_b, pps, idr]), true, 300),
    ];
    let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
    let params = StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(&[sps_a])],
        pps: vec![annexb(&[pps])],
        ..StreamParameters::default()
    };

    // Seed a real recordings row so the drained segment's FK insert
    // succeeds; the mocked repo replays its id for the first `start`.
    let first_recording = SqlxRecordingRepo::new(pool.clone())
        .start(camera_id, Timestamp::now())
        .await
        .unwrap()
        .id;
    let mut recordings = falcon_db::MockRecordingRepo::new();
    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let starts_clone = starts.clone();
    recordings
        .expect_start_as()
        .returning(move |_, camera_id, at| {
            if starts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(falcon_db::Recording {
                    id: first_recording,
                    camera_id,
                    started_at: at,
                    ended_at: None,
                    status: falcon_db::RecordingStatus::Active,
                    init_storage_key: None,
                })
            } else {
                Err(falcon_db::DbError::InvalidRow {
                    entity: "recording",
                    source: "synthetic outage at rollover start".into(),
                })
            }
        });
    recordings.expect_set_init_key().returning(|_, _| Ok(()));
    let ends: Arc<parking_lot::Mutex<Vec<(RecordingId, falcon_db::RecordingStatus)>>> =
        Arc::new(parking_lot::Mutex::new(Vec::new()));
    let ends_clone = ends.clone();
    recordings.expect_end().returning(move |rid, _, status| {
        ends_clone.lock().push((rid, status));
        Ok(())
    });

    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(80),
        max_segment_duration: Duration::from_millis(500),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let recorder = Recorder::new(
        cfg,
        storage,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        Arc::new(SqlxSegmentRepo::new(pool.clone())),
        chunk_repo(&pool),
        Arc::new(recordings),
        Arc::new(BroadcastEventBus::new(32)),
    );
    let result = recorder.run(params, stream, CancellationToken::new()).await;
    assert!(result.is_err(), "the rollover start failure must propagate");

    assert_eq!(
        *ends.lock(),
        vec![(first_recording, falcon_db::RecordingStatus::Completed)],
        "exactly one end, Completed — the finalization must not re-end \
         the already-completed recording as Failed"
    );
}

/// Rollover audio partitioning: the old recording's final segment carries only
/// audio with `pts <` the rollover keyframe's; buffered audio at/past the
/// boundary belongs to the NEW recording's first segment — the same rule every
/// normal cut applies, previously violated by the wholesale drain.
#[tokio::test]
async fn rollover_partitions_audio_at_the_boundary() {
    use falcon_media::AudioCodec;

    fn nal_header(unit_type: u8) -> u8 {
        0x60 | (unit_type & 0x1f)
    }
    fn annexb(nals: &[&[u8]]) -> Bytes {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(nal);
        }
        Bytes::from(out)
    }
    fn video(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload,
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe,
            received_at: Timestamp::now(),
        }
    }
    fn audio(marker: &'static [u8], pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::from_static(marker),
            kind: FrameKind::Audio(AudioCodec::Pcm),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe: false,
            received_at: Timestamp::now(),
        }
    }

    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let sps_a: &[u8] = &[nal_header(7), 0x42, 0x00, 0x1f];
    let sps_b: &[u8] = &[nal_header(7), 0x64, 0x00, 0x28];
    let pps: &[u8] = &[nal_header(8), 0xce, 0x3c, 0x80];
    let idr: &[u8] = &[nal_header(5), 0x88, 0x84, 0x00];
    let slice: &[u8] = &[nal_header(1), 0x9a, 0x00];

    // AUD2 (pts 350 >= the t=300 boundary) is buffered when the SPS-B
    // keyframe arrives: it must ride the NEW recording's first segment.
    let frames = vec![
        video(annexb(&[sps_a, pps, idr]), true, 0),
        audio(b"AUD1", 20),
        video(annexb(&[slice]), false, 50),
        audio(b"AUD2", 350),
        video(annexb(&[sps_b, pps, idr]), true, 300),
        video(annexb(&[slice]), false, 350),
    ];
    let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
    let params = StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(&[sps_a])],
        pps: vec![annexb(&[pps])],
        ..StreamParameters::default()
    };

    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(80),
        max_segment_duration: Duration::from_millis(500),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let recorder = Recorder::new(
        cfg,
        storage.clone(),
        // Concat muxer: segment bytes are the frame payloads verbatim,
        // so audio placement is directly observable.
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunk_repo(&pool),
        recordings.clone(),
        Arc::new(BroadcastEventBus::new(32)),
    );
    let last_rid = recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let all = recordings
        .list_for_camera(camera_id, u32::MAX, 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 2, "exactly one rollover: two recordings");
    let old = all.iter().find(|r| r.id != last_rid).unwrap();

    let recording_bytes = |rid| {
        let segments = segments.clone();
        let storage = storage.clone();
        async move {
            let mut bytes = Vec::new();
            for s in segments.list_for_recording(rid, u32::MAX, 0).await.unwrap() {
                bytes.extend_from_slice(&read_segment(&storage, &s).await);
            }
            bytes
        }
    };
    let contains =
        |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);

    let old_bytes = recording_bytes(old.id).await;
    let new_bytes = recording_bytes(last_rid).await;
    assert!(
        contains(&old_bytes, b"AUD1"),
        "pre-boundary audio rides the old recording"
    );
    assert!(
        !contains(&old_bytes, b"AUD2"),
        "audio at/past the rollover boundary must NOT leak into the old \
         recording's final segment"
    );
    assert!(
        contains(&new_bytes, b"AUD2"),
        "post-boundary audio belongs to the new recording's first segment"
    );
}

/// The rollover comparison is codec-symmetric — on an H.265 stream a
/// mid-stream VPS change (SPS/PPS unchanged) rolls over to a fresh recording,
/// and identical VPS/SPS/PPS re-sends never do. Runs the production
/// `Mp4SegmentMuxer` (hvcC init construction) with full parity to the
/// H.264 sibling above: two recordings, distinct init segment keys with real
/// bytes, sequences restarting at 0.
#[tokio::test]
async fn h265_vps_change_rolls_over_to_new_recording() {
    use falcon_media::Mp4SegmentMuxer;

    fn frame(payload: Bytes, is_keyframe: bool, pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload,
            kind: FrameKind::Video(VideoCodec::H265),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe,
            received_at: Timestamp::now(),
        }
    }
    fn annexb(nals: &[&[u8]]) -> Bytes {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(nal);
        }
        Bytes::from(out)
    }

    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let vps_a = falcon_media::fixtures::h265::VPS;
    let mut vps_b = vps_a;
    vps_b[23] ^= 0x10;
    let sps = falcon_media::fixtures::h265::SPS;
    let pps = falcon_media::fixtures::h265::PPS;
    let idr = falcon_media::fixtures::h265::IDR_HEAD;
    let trail: &[u8] = &[0x02, 0x01, 0x9a];

    let frames = vec![
        frame(annexb(&[&vps_a, &sps, &pps, &idr]), true, 0),
        frame(annexb(&[trail]), false, 50),
        // Identical re-send: must NOT roll over.
        frame(annexb(&[&vps_a, &sps, &pps, &idr]), true, 100),
        frame(annexb(&[trail]), false, 150),
        // VPS flips a byte: rollover.
        frame(annexb(&[&vps_b, &sps, &pps, &idr]), true, 300),
        frame(annexb(&[trail]), false, 350),
    ];
    let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));

    let params = StreamParameters {
        video_codec: Some(VideoCodec::H265),
        vps: vec![annexb(&[&vps_a])],
        sps: vec![annexb(&[&sps])],
        pps: vec![annexb(&[&pps])],
        ..StreamParameters::default()
    };

    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(80),
        max_segment_duration: Duration::from_millis(500),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let recorder = Recorder::new(
        cfg,
        storage.clone(),
        Arc::new(Mp4SegmentMuxer::new()),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunk_repo(&pool),
        recordings.clone(),
        bus,
    );

    recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let all = recordings
        .list_for_camera(camera_id, u32::MAX, 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 2, "exactly one rollover: two recordings");

    // Each recording owns a distinct init segment with real bytes
    // (parity with the H.264 sibling: one init per recording).
    let init_keys: Vec<String> = all
        .iter()
        // Every recording must carry an init key (asserted via unwrap —
        // the tests module allows it).
        .map(|r| r.init_storage_key.clone().unwrap())
        .collect();
    assert_ne!(init_keys[0], init_keys[1]);
    for key in &init_keys {
        let got = storage
            .get_object(&StorageKey::new(key.clone()).unwrap(), camera_id)
            .await
            .unwrap();
        assert!(!got.is_empty(), "init {key} must have bytes");
    }

    // Both recordings hold segments; sequences restart at 0.
    for rid in all.iter().map(|r| r.id) {
        let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
        assert!(!segs.is_empty(), "recording {rid} must have segments");
        assert_eq!(segs.iter().map(|s| s.sequence).min(), Some(0));
    }
}

/// Audio frames on the stream ride into the muxed segments as a second traf,
/// never influence cuts, and the recording completes normally. Audio arriving
/// while no segment is open is dropped, not leaked into the next recording.
#[tokio::test]
async fn audio_frames_ride_into_segments() {
    use falcon_media::Mp4SegmentMuxer;
    use falcon_media::{AudioCodec, AudioParameters, PcmLaw};

    fn video(payload: &[u8], is_keyframe: bool, pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(payload),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe,
            received_at: Timestamp::now(),
        }
    }
    fn audio(byte: u8, pts_ms: u64) -> MediaFrame {
        MediaFrame {
            payload: Bytes::copy_from_slice(&[byte, byte]),
            kind: FrameKind::Audio(AudioCodec::Pcm),
            pts: Duration::from_millis(pts_ms),
            dts: Duration::from_millis(pts_ms),
            is_keyframe: false,
            received_at: Timestamp::now(),
        }
    }

    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let idr: &[u8] = &[0, 0, 0, 1, 0x65, 0x88];
    let inter: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a];

    // Audio at t=0 arrives BEFORE any video: dropped (no open segment).
    // Keyframes at 0/100/200 ms with a 80 ms target cut at each keyframe.
    let frames = vec![
        audio(0x01, 0),
        video(idr, true, 0),
        audio(0x02, 20),
        video(inter, false, 50),
        audio(0x03, 90),
        video(idr, true, 100),
        audio(0x04, 120),
        video(inter, false, 150),
        video(idr, true, 200),
    ];
    let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));

    let params = StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f,
        ])],
        pps: vec![Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
        ])],
        audio: Some(AudioParameters {
            codec: AudioCodec::Pcm,
            sample_rate: 8_000,
            channels: 1,
            audio_specific_config: Bytes::new(),
            frame_length: None,
            law: Some(PcmLaw::Ulaw),
        }),
        ..StreamParameters::default()
    };
    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(80),
        max_segment_duration: Duration::from_millis(500),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let recorder = Recorder::new(
        cfg,
        storage.clone(),
        Arc::new(Mp4SegmentMuxer::new()),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunk_repo(&pool),
        recordings,
        Arc::new(BroadcastEventBus::new(32)),
    );
    let rid = recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
    assert!(segs.len() >= 2, "expected at least two segments");
    let count_traf = |bytes: &[u8]| bytes.windows(4).filter(|w| w == b"traf").count();
    let mut audio_trafs = 0usize;
    for s in &segs {
        let got = read_segment(&storage, s).await;
        let trafs = count_traf(&got);
        assert!((1..=2).contains(&trafs), "1 or 2 trafs, got {trafs}");
        if trafs == 2 {
            audio_trafs += 1;
        }
    }
    assert!(
        audio_trafs >= 2,
        "audio frames must ride into the segments they belong to"
    );
}

/// An error escaping the frame loop (here: the motion gate) must still
/// finalize the recording row as `Failed`. A recording leaked `active` would
/// claim the camera is recording forever, and its last chunk would be sealed
/// by the chunk sweep, not the recording's end.
#[tokio::test]
async fn motion_gate_error_ends_recording_as_failed() {
    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let cfg = RecorderConfig::defaults_for_camera(camera_id);
    /// A gate whose every verdict is an error.
    struct FailingGate;
    #[async_trait::async_trait]
    impl MotionGate for FailingGate {
        async fn decide(
            &self,
            _frame: &MediaFrame,
        ) -> Result<MotionDecision, falcon_media::StreamError> {
            Err(falcon_media::StreamError::Ingest(
                "synthetic gate failure".into(),
            ))
        }
        fn name(&self) -> &'static str {
            "failing"
        }
    }
    let motion = FailingGate;
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let recorder = Recorder::new(
        cfg,
        storage,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(motion),
        segments,
        chunk_repo(&pool),
        recordings.clone(),
        Arc::new(BroadcastEventBus::new(32)),
    );
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(1))
        .with_total_frames(10);
    let (params, stream) = ingest.start().await.unwrap();
    let result = recorder.run(params, stream, CancellationToken::new()).await;
    assert!(result.is_err(), "gate failure must propagate");

    let all = recordings
        .list_for_camera(camera_id, u32::MAX, 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    let rec = &all[0];
    assert_eq!(
        rec.status,
        falcon_db::RecordingStatus::Failed,
        "recording must not be leaked as active"
    );
    assert!(rec.ended_at.is_some(), "ended_at must be set");
}

/// A storage `put` failure while sealing the recording's chunk must
/// likewise end the recording (`Failed`), not leak it `active`. The
/// chunk stays open, for boot recovery to upload.
#[tokio::test]
async fn storage_put_failure_ends_recording_as_failed() {
    use falcon_storage::MockStorage;

    let camera_id = CameraId::new();
    let (pool, _) = setup(camera_id).await;
    // Init upload succeeds; every chunk upload fails.
    let mut storage = MockStorage::new();
    storage.expect_put().returning(|key, _, _| {
        if key.as_str().ends_with("/init.m4s") {
            Ok(())
        } else {
            Err(falcon_storage::StorageError::Backend {
                backend: "mock".into(),
                source: falcon_storage::BackendError::Io(std::io::Error::other(
                    "synthetic put failure",
                )),
            })
        }
    });
    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(20),
        max_segment_duration: Duration::from_millis(100),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let chunks = chunk_repo(&pool);
    let recorder = Recorder::new(
        cfg,
        Arc::new(ChunkStore::new(Arc::new(storage), Spool::memory())),
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        segments,
        chunks.clone(),
        recordings.clone(),
        Arc::new(BroadcastEventBus::new(32)),
    );
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(2))
        .with_keyframe_every(5)
        .with_total_frames(200);
    let (params, stream) = ingest.start().await.unwrap();
    let result = recorder.run(params, stream, CancellationToken::new()).await;
    assert!(result.is_err(), "storage failure must propagate");

    let all = recordings
        .list_for_camera(camera_id, u32::MAX, 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].status, falcon_db::RecordingStatus::Failed);
    assert!(all[0].ended_at.is_some());
    assert_eq!(
        chunks.list_open(10).await.unwrap().len(),
        1,
        "the unsealed chunk is left open for recovery"
    );
}

/// `storage:writes` (adr/0072) degrades once however many recordings a
/// failing store ends, and recovers when a whole chunk is stored, not
/// when only the init segment is.
#[tokio::test]
async fn a_failing_store_degrades_writes_until_a_chunk_is_stored() {
    use falcon_core::HealthStatus;
    use falcon_storage::MockStorage;
    use futures::StreamExt as _;
    use std::sync::atomic::{AtomicBool, Ordering};

    let camera_id = CameraId::new();
    let (pool, _) = setup(camera_id).await;
    let full = Arc::new(AtomicBool::new(true));
    let mut storage = MockStorage::new();
    let refuses = full.clone();
    storage.expect_put().returning(move |key, _, _| {
        if key.as_str().ends_with("/init.m4s") || !refuses.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(falcon_storage::StorageError::Backend {
                backend: "mock".into(),
                source: falcon_storage::BackendError::Io(std::io::Error::other("full")),
            })
        }
    });
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(1_024));
    let mut events = bus.subscribe();
    let recorder = Recorder::new(
        RecorderConfig {
            target_segment_duration: Duration::from_millis(20),
            max_segment_duration: Duration::from_millis(100),
            ..RecorderConfig::defaults_for_camera(camera_id)
        },
        Arc::new(ChunkStore::new(Arc::new(storage), Spool::memory())),
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        Arc::new(SqlxSegmentRepo::new(pool.clone())),
        chunk_repo(&pool),
        Arc::new(SqlxRecordingRepo::new(pool.clone())),
        bus.clone(),
    )
    .with_storage_health(Arc::new(HealthSignal::new("storage:writes", bus.clone())));
    let mut told = Vec::new();
    for refused in [true, true, false, false] {
        full.store(refused, Ordering::Relaxed);
        let ingest = SyntheticCameraIngest::new(camera_id)
            .with_frame_interval(Duration::from_millis(2))
            .with_keyframe_every(5)
            .with_total_frames(50);
        let (params, stream) = ingest.start().await.unwrap();
        let result = recorder.run(params, stream, CancellationToken::new()).await;
        assert_eq!(result.is_err(), refused);
        while let Some(Some(event)) = futures::FutureExt::now_or_never(events.next()) {
            if let EventPayload::SystemHealth(health) = event.payload {
                assert_eq!(health.component, "storage:writes");
                told.push((refused, health.status));
            }
        }
    }
    assert_eq!(
        told,
        [(true, HealthStatus::Degraded), (false, HealthStatus::Up)]
    );
}

#[tokio::test]
async fn cancellation_returns_promptly() {
    let camera_id = CameraId::new();
    let (pool, storage) = setup(camera_id).await;
    let cfg = RecorderConfig::defaults_for_camera(camera_id);
    let muxer: Arc<dyn SegmentMuxer> = Arc::new(ConcatSegmentMuxer);
    let motion: Arc<dyn MotionGate> = Arc::new(AlwaysRecord);
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let recordings: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(32));
    let recorder = Recorder::new(
        cfg,
        storage,
        muxer,
        motion,
        segments,
        chunk_repo(&pool),
        recordings,
        bus,
    );
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(5))
        .with_total_frames(10_000);
    let (params, stream) = ingest.start().await.unwrap();
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_clone.cancel();
    });
    // Bound the whole run so a cancellation regression FAILS the test
    // instead of wedging it (the synthetic stream would otherwise feed
    // 10k frames for ~50s).
    // The timeout Err means the recorder did not return promptly.
    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        recorder.run(params, stream, cancel),
    )
    .await
    .unwrap()
    .unwrap();
}

/// A gate that sees motion only in frames whose PTS falls in `[from, to)`.
struct WindowGate {
    from: Duration,
    to: Duration,
}

#[async_trait::async_trait]
impl MotionGate for WindowGate {
    async fn decide(
        &self,
        frame: &MediaFrame,
    ) -> Result<MotionDecision, falcon_media::StreamError> {
        Ok(if (self.from..self.to).contains(&frame.pts) {
            MotionDecision::Record
        } else {
            MotionDecision::Skip
        })
    }
    fn name(&self) -> &'static str {
        "window"
    }
}

/// adr/0066: the gate's verdict never drops a frame. Every frame is
/// recorded, and only the chunks holding frames with motion are sealed
/// as having motion, for retention to judge later.
#[tokio::test]
async fn the_gate_marks_chunks_and_drops_no_frame() {
    let camera_id = CameraId::new();
    let (pool, media) = setup(camera_id).await;
    let cfg = RecorderConfig {
        target_segment_duration: Duration::from_millis(40),
        max_segment_duration: Duration::from_millis(200),
        chunk_duration: Duration::from_millis(200),
        ..RecorderConfig::defaults_for_camera(camera_id)
    };
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let chunks = chunk_repo(&pool);
    let recorder = Recorder::new(
        cfg,
        media,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(WindowGate {
            from: Duration::from_millis(800),
            to: Duration::from_millis(900),
        }),
        segments.clone(),
        chunks.clone(),
        Arc::new(SqlxRecordingRepo::new(pool.clone())),
        Arc::new(BroadcastEventBus::new(64)),
    );
    // 2 s of media: 10 ms frames, a keyframe every 40 ms.
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(10))
        .with_keyframe_every(4)
        .with_total_frames(200);
    let (params, stream) = ingest.start().await.unwrap();
    let rid = recorder
        .run(params, stream, CancellationToken::new())
        .await
        .unwrap();

    let segs = segments.list_for_recording(rid, u32::MAX, 0).await.unwrap();
    let recorded: f64 = segs.iter().map(|s| s.duration_seconds).sum();
    assert!(
        recorded >= 1.95,
        "every frame is recorded, motion or not: {recorded}s of 2s"
    );

    let mut keys: Vec<&str> = segs.iter().map(|s| s.storage_key.as_str()).collect();
    keys.dedup();
    let mut with_motion = Vec::new();
    for key in &keys {
        let chunk = chunks.get(key).await.unwrap().unwrap();
        assert_eq!(chunk.state, ChunkState::Sealed);
        if chunk.motion {
            with_motion.push(chunk);
        }
    }
    assert!(
        !with_motion.is_empty() && with_motion.len() < keys.len(),
        "only the chunks holding the motion are marked: {} of {}",
        with_motion.len(),
        keys.len()
    );
    // Every marked chunk holds a fragment of the motion window: frame
    // `n` has PTS `n * 10 ms` (media time, never wall-clock) and a
    // segment is 4 frames, so motion at 800-900 ms falls in segments
    // 19 to 23 however late the host delivers each frame.
    for chunk in &with_motion {
        let held: Vec<_> = segs
            .iter()
            .filter(|s| s.storage_key == chunk.storage_key)
            .collect();
        let first = held.first().unwrap().sequence;
        let last = held.last().unwrap().sequence;
        assert!(
            first <= 23 && last >= 19,
            "{} holds segments {first}..={last}",
            chunk.storage_key
        );
    }
}
