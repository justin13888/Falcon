//! How a recording starts when its session opens between keyframes
//! (adr/0090).

mod init_segment;

use falcon_media::{AudioCodec, AudioParameters, Mp4SegmentMuxer, PcmLaw};
use jiff::SignedDuration;

use super::*;

/// The camera of #138: 15 fps, a keyframe every 2 s.
const FPS: u64 = 15;
const GOP: u64 = 30;

fn at(pts: Duration) -> SignedDuration {
    SignedDuration::try_from(pts).unwrap()
}

/// Frame `n` of the session, arriving `pts` after `base`.
fn video(codec: VideoCodec, base: Timestamp, n: u64, is_keyframe: bool) -> MediaFrame {
    let payload: &[u8] = match (codec, is_keyframe) {
        (VideoCodec::H264, true) => &[0, 0, 0, 1, 0x65, 0x88],
        (VideoCodec::H264, false) => &[0, 0, 0, 1, 0x41, 0x9a],
        (VideoCodec::H265, true) => &[0, 0, 0, 1, 0x28, 0x01, 0xaf],
        (VideoCodec::H265, false) => &[0, 0, 0, 1, 0x02, 0x01, 0xd0],
    };
    assert_eq!(
        falcon_media::nal::access_unit_is_keyframe(codec, payload),
        is_keyframe
    );
    let pts = Duration::from_millis(n * 1000 / FPS);
    MediaFrame {
        payload: Bytes::from_static(payload),
        kind: FrameKind::Video(codec),
        pts,
        dts: pts,
        is_keyframe,
        received_at: base + at(pts),
    }
}

/// 20 ms of G.711.
fn audio(base: Timestamp, pts_ms: u64) -> MediaFrame {
    let pts = Duration::from_millis(pts_ms);
    MediaFrame {
        payload: Bytes::from(vec![0x55; 160]),
        kind: FrameKind::Audio(AudioCodec::Pcm),
        pts,
        dts: pts,
        is_keyframe: false,
        received_at: base + at(pts),
    }
}

/// `count` frames whose first keyframe is frame `first_keyframe`.
fn session(codec: VideoCodec, base: Timestamp, first_keyframe: u64, count: u64) -> Vec<MediaFrame> {
    (0..count)
        .map(|n| {
            let key = n >= first_keyframe && (n - first_keyframe).is_multiple_of(GOP);
            video(codec, base, n, key)
        })
        .collect()
}

fn params(codec: VideoCodec, with_audio: bool) -> StreamParameters {
    use falcon_media::fixtures::h265;
    let nal = |bytes: &[u8]| vec![Bytes::from([&[0, 0, 0, 1], bytes].concat())];
    let audio = with_audio.then(|| AudioParameters {
        codec: AudioCodec::Pcm,
        sample_rate: 8_000,
        channels: 1,
        audio_specific_config: Bytes::new(),
        frame_length: None,
        law: Some(PcmLaw::Ulaw),
    });
    let (vps, sps, pps) = match codec {
        VideoCodec::H264 => (
            Vec::new(),
            nal(&[0x67, 0x42, 0xc0, 0x1f]),
            nal(&[0x68, 0xce, 0x3c, 0x80]),
        ),
        VideoCodec::H265 => (nal(&h265::VPS), nal(&h265::SPS), nal(&h265::PPS)),
    };
    StreamParameters {
        video_codec: Some(codec),
        vps,
        sps,
        pps,
        audio,
        ..StreamParameters::default()
    }
}

/// One track of a fragment: where it starts and its samples, as (ticks,
/// sync). Audio samples carry no sync flag.
#[derive(Debug, Default)]
struct Run {
    base: u64,
    samples: Vec<(u32, bool)>,
}

impl Run {
    fn ticks(&self) -> u64 {
        self.samples.iter().map(|(d, _)| u64::from(*d)).sum()
    }
}

fn u32_at(data: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap())
}

/// The tracks of a fragment the recorder muxed: video, then audio.
fn runs(data: &[u8], out: &mut Vec<Run>) {
    let mut pos = 0;
    while pos + 8 <= data.len() {
        let size = u32_at(data, pos) as usize;
        let body = &data[pos + 8..pos + size];
        match &data[pos + 4..pos + 8] {
            b"moof" => runs(body, out),
            b"traf" => {
                out.push(Run::default());
                runs(body, out);
            }
            b"tfdt" => {
                out.last_mut().unwrap().base = u64::from_be_bytes(body[4..12].try_into().unwrap());
            }
            b"trun" => {
                let has_flags = u32_at(body, 0) & 0x400 != 0;
                let entry = if has_flags { 16 } else { 8 };
                out.last_mut().unwrap().samples = body[12..]
                    .chunks_exact(entry)
                    .map(|s| (u32_at(s, 0), has_flags && u32_at(s, 8) & 0x1_0000 == 0))
                    .collect();
            }
            _ => {}
        }
        pos += size;
    }
}

struct Rig {
    pool: Pool,
    media: Arc<ChunkStore>,
    recorder: Recorder,
}

impl Rig {
    async fn new(motion: Arc<dyn MotionGate>) -> Self {
        Self::with_muxer(motion, Arc::new(Mp4SegmentMuxer::new())).await
    }

    async fn with_muxer(motion: Arc<dyn MotionGate>, muxer: Arc<dyn SegmentMuxer>) -> Self {
        Self::with(motion, muxer, Arc::new(OpendalStorage::memory().unwrap())).await
    }

    async fn with_stores(stores: Arc<dyn Storage>) -> Self {
        Self::with(
            Arc::new(AlwaysRecord),
            Arc::new(Mp4SegmentMuxer::new()),
            stores,
        )
        .await
    }

    async fn with(
        motion: Arc<dyn MotionGate>,
        muxer: Arc<dyn SegmentMuxer>,
        stores: Arc<dyn Storage>,
    ) -> Self {
        let camera_id = CameraId::new();
        let (pool, _) = setup(camera_id).await;
        let media = Arc::new(ChunkStore::new(stores, Spool::memory()));
        let recorder = Recorder::new(
            RecorderConfig::defaults_for_camera(camera_id),
            media.clone(),
            muxer,
            motion,
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            chunk_repo(&pool),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            Arc::new(BroadcastEventBus::new(32)),
        );
        Self {
            pool,
            media,
            recorder,
        }
    }

    /// Record `frames` as one session and read back what was stored.
    async fn record(
        &self,
        params: StreamParameters,
        frames: Vec<MediaFrame>,
    ) -> Vec<(Segment, Vec<Run>)> {
        let recording = self.run(params, frames).await.unwrap();
        self.stored(recording).await
    }

    async fn run(
        &self,
        params: StreamParameters,
        frames: Vec<MediaFrame>,
    ) -> Result<RecordingId, RecordError> {
        let stream: FrameStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
        self.recorder
            .run(params, stream, CancellationToken::new())
            .await
    }

    /// The camera's recordings, oldest first.
    async fn recordings(&self) -> Vec<Recording> {
        let mut all = SqlxRecordingRepo::new(self.pool.clone())
            .list_for_camera(self.recorder.config.camera_id, 100, 0)
            .await
            .unwrap();
        all.sort_by_key(|r| r.started_at);
        all
    }

    /// The init segment players of `recording` are served.
    async fn init(&self, recording: &Recording) -> Bytes {
        let key = StorageKey::new(recording.init_storage_key.clone().unwrap()).unwrap();
        self.media
            .get_object(&key, recording.camera_id)
            .await
            .unwrap()
    }

    /// What was stored of `recording`.
    async fn stored(&self, recording: RecordingId) -> Vec<(Segment, Vec<Run>)> {
        let mut stored = Vec::new();
        for segment in SqlxSegmentRepo::new(self.pool.clone())
            .list_for_recording(recording, u32::MAX, 0)
            .await
            .unwrap()
        {
            let mut tracks = Vec::new();
            runs(&read_segment(&self.media, &segment).await, &mut tracks);
            stored.push((segment, tracks));
        }
        stored
    }
}

/// `ticks` of the 90 kHz video track, in seconds.
#[allow(clippy::cast_precision_loss)]
fn video_seconds(ticks: u64) -> f64 {
    ticks as f64 / 90_000.0
}

/// The index row, the media in the segment, and the media clock of the
/// recording agree for every segment but the length of the last, which ends
/// at its last frame.
fn assert_in_step(stored: &[(Segment, Vec<Run>)]) {
    let origin = stored[0].0.started_at;
    let mut listed = 0.0;
    for (i, (segment, tracks)) in stored.iter().enumerate() {
        let video = &tracks[0];
        let base = video_seconds(video.base);
        assert!(
            (base - listed).abs() < 0.002,
            "segment {i} starts at {base} s in the media and {listed} s in the playlist"
        );
        let wall = segment.started_at.duration_since(origin).as_secs_f64();
        assert!(
            (wall - base).abs() < 0.002,
            "segment {i} is indexed {wall} s in, and its media starts at {base} s"
        );
        if i + 1 < stored.len() {
            let held = video_seconds(video.ticks());
            assert!(
                (held - segment.duration_seconds).abs() < 0.002,
                "segment {i} is listed as {} s and holds {held} s",
                segment.duration_seconds
            );
        }
        listed += segment.duration_seconds;
    }
}

fn samples(stored: &[(Segment, Vec<Run>)]) -> usize {
    stored.iter().map(|(_, t)| t[0].samples.len()).sum()
}

/// #138: a session that opens 1.667 s before a keyframe. Its recording
/// starts at that keyframe and keeps every frame from there on.
#[tokio::test]
async fn a_recording_opened_between_keyframes_starts_at_the_first_one() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        let rig = Rig::new(Arc::new(AlwaysRecord)).await;
        let base = Timestamp::now();
        let stored = rig
            .record(params(codec, false), session(codec, base, 25, 130))
            .await;

        let (first, tracks) = &stored[0];
        assert!((first.duration_seconds - 2.0).abs() < 0.002, "{first:?}");
        assert!(first.is_keyframe_aligned);
        assert!(tracks[0].samples[0].1, "{codec:?}: starts on a sync sample");
        assert_eq!(
            first.started_at.as_millisecond(),
            (base + at(Duration::from_millis(1666))).as_millisecond()
        );
        assert_in_step(&stored);
        assert!(stored.iter().all(|(s, _)| s.is_keyframe_aligned));
        assert_eq!(samples(&stored), 105, "every frame from the keyframe on");
    }
}

/// Audio starts with the video it plays beside: what plays before the first
/// keyframe goes, whenever it arrived, and what plays after it stays at its
/// own time.
#[tokio::test]
async fn audio_keeps_step_with_a_recording_opened_between_keyframes() {
    let rig = Rig::new(Arc::new(AlwaysRecord)).await;
    let base = Timestamp::now();
    // The keyframe plays at 1666 ms. Audio runs 60 ms ahead of the video in
    // the first session and 60 ms behind it in the second.
    for ahead in [true, false] {
        let mut order: Vec<(i64, MediaFrame)> = Vec::new();
        for frame in session(VideoCodec::H264, base, 25, 130) {
            order.push((i64::try_from(frame.pts.as_millis()).unwrap(), frame));
        }
        for ms in (0..8_600u64).step_by(20) {
            let shift = if ahead { -60 } else { 60 };
            order.push((i64::try_from(ms).unwrap() + shift, audio(base, ms)));
        }
        order.sort_by_key(|(arrival, _)| *arrival);
        let stored = rig
            .record(
                params(VideoCodec::H264, true),
                order.into_iter().map(|(_, f)| f).collect(),
            )
            .await;
        assert_in_step(&stored);
        // The first audio frame to play from 1666 ms on is the one at 1680:
        // 14 ms, or 112 ticks of 8 kHz, into the recording.
        let track = &stored[0].1[1];
        assert_eq!(track.base, 112, "ahead: {ahead}");
        // From there no sound is lost, doubled or moved. Audio that arrives
        // behind the keyframe of a cut is stored in the next segment.
        for pair in stored.windows(2) {
            let (earlier, later) = (&pair[0].1[1], &pair[1].1[1]);
            assert_eq!(earlier.base + earlier.ticks(), later.base, "ahead: {ahead}");
        }
    }
}

/// A camera whose stream never marks a keyframe is recorded from its first
/// frame, in segments of the longest length.
#[tokio::test]
async fn a_camera_that_never_marks_a_keyframe_is_recorded_whole() {
    let rig = Rig::new(Arc::new(AlwaysRecord)).await;
    let base = Timestamp::now();
    let stored = rig
        .record(
            params(VideoCodec::H264, false),
            session(VideoCodec::H264, base, u64::MAX, 300),
        )
        .await;
    assert_eq!(samples(&stored), 300);
    assert_in_step(&stored);
    let first = &stored[0].0;
    assert!((first.duration_seconds - 8.0).abs() < 0.002, "{first:?}");
    assert!(!first.is_keyframe_aligned);
    assert_eq!(first.started_at.as_millisecond(), base.as_millisecond());
}

/// So is one whose first keyframe comes later than that, and one whose
/// session ends before any.
#[tokio::test]
async fn no_frame_is_lost_to_a_keyframe_that_comes_late_or_not_at_all() {
    for (first_keyframe, count) in [(150, 300), (100, 40)] {
        let rig = Rig::new(Arc::new(AlwaysRecord)).await;
        let stored = rig
            .record(
                params(VideoCodec::H264, false),
                session(VideoCodec::H264, Timestamp::now(), first_keyframe, count),
            )
            .await;
        assert_eq!(samples(&stored) as u64, count);
        assert_in_step(&stored);
        assert!(!stored[0].0.is_keyframe_aligned);
    }
}

/// Motion in frames that are not kept still marks the first chunk, so
/// retention keeps the footage after it.
#[tokio::test]
async fn motion_before_the_first_keyframe_marks_the_first_chunk() {
    let rig = Rig::new(Arc::new(WindowGate {
        from: Duration::ZERO,
        to: Duration::from_millis(500),
    }))
    .await;
    let stored = rig
        .record(
            params(VideoCodec::H264, false),
            session(VideoCodec::H264, Timestamp::now(), 25, 130),
        )
        .await;
    let key = &stored[0].0.storage_key;
    let chunk = chunk_repo(&rig.pool).get(key).await.unwrap().unwrap();
    assert!(chunk.motion);
}

/// `params` with another parameter set, as a camera sends in band once its
/// settings changed after the session was described.
fn changed(codec: VideoCodec) -> StreamParameters {
    let mut params = params(codec, false);
    let sets = match codec {
        VideoCodec::H264 => &mut params.sps,
        VideoCodec::H265 => &mut params.vps,
    };
    let mut nal = sets[0].to_vec();
    *nal.last_mut().unwrap() ^= 0x10;
    sets[0] = Bytes::from(nal);
    params
}

/// `session`, whose keyframes carry the parameter sets of `changed`.
fn changed_session(codec: VideoCodec, first_keyframe: u64, count: u64) -> Vec<MediaFrame> {
    let sets = changed(codec);
    let sets = [sets.vps, sets.sps, sets.pps].concat().concat();
    let mut frames = session(codec, Timestamp::now(), first_keyframe, count);
    for frame in frames.iter_mut().filter(|f| f.is_keyframe) {
        frame.payload = Bytes::from([&sets[..], &frame.payload[..]].concat());
    }
    frames
}

/// The parameter set `changed` changes, without its start code.
fn changing_set(params: &StreamParameters) -> &[u8] {
    &params.vps.first().unwrap_or(&params.sps[0])[4..]
}

/// Whether `init` was built from `params`, told by the set `changed` changes.
fn holds(init: &[u8], params: &StreamParameters) -> bool {
    let set = changing_set(params);
    init.windows(set.len()).any(|w| w == set)
}

/// A first keyframe whose parameter sets differ from the session's starts
/// the one recording there is, under those sets.
#[tokio::test]
async fn a_first_keyframe_with_new_parameter_sets_leaves_no_empty_recording() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        for first_keyframe in [0, 25] {
            let rig = Rig::new(Arc::new(AlwaysRecord)).await;
            let stored = rig
                .record(
                    params(codec, false),
                    changed_session(codec, first_keyframe, 130),
                )
                .await;
            assert_eq!(samples(&stored) as u64, 130 - first_keyframe);
            assert!(stored[0].1[0].samples[0].1, "starts on a sync sample");
            assert_eq!(stored[0].0.sequence, 0);
            assert_in_step(&stored);

            let recordings = rig.recordings().await;
            assert_eq!(recordings.len(), 1, "{codec:?}: {recordings:?}");
            assert_eq!(recordings[0].status, RecordingStatus::Completed);
            let init = rig.init(&recordings[0]).await;
            assert!(holds(&init, &changed(codec)), "{codec:?}");
            assert!(!holds(&init, &params(codec, false)), "{codec:?}");
        }
    }
}

/// Builds the first `limit` init segments and no other.
struct FewInits {
    inner: Mp4SegmentMuxer,
    limit: usize,
    asked: std::sync::atomic::AtomicUsize,
}

impl FewInits {
    fn new(limit: usize) -> Self {
        Self {
            inner: Mp4SegmentMuxer::new(),
            limit,
            asked: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl SegmentMuxer for FewInits {
    async fn init_segment(
        &self,
        params: &StreamParameters,
    ) -> Result<Bytes, falcon_media::StreamError> {
        let asked = self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if asked >= self.limit {
            return Err(falcon_media::StreamError::Ingest("no init".into()));
        }
        self.inner.init_segment(params).await
    }
    async fn build_segment(
        &self,
        params: &StreamParameters,
        frames: &[MediaFrame],
        duration: Duration,
    ) -> Result<Bytes, falcon_media::StreamError> {
        self.inner.build_segment(params, frames, duration).await
    }
    fn name(&self) -> &'static str {
        "few-inits"
    }
    fn content_type(&self) -> &'static str {
        self.inner.content_type()
    }
}

/// A gate that fails on keyframes.
struct NoKeyframes;

#[async_trait::async_trait]
impl MotionGate for NoKeyframes {
    async fn decide(
        &self,
        frame: &MediaFrame,
    ) -> Result<MotionDecision, falcon_media::StreamError> {
        if frame.is_keyframe {
            return Err(falcon_media::StreamError::Ingest("a keyframe".into()));
        }
        Ok(MotionDecision::Skip)
    }
    fn name(&self) -> &'static str {
        "no-keyframes"
    }
}

/// Video held for a keyframe is worthless once one has come, even where the
/// recording then fails to start at it.
#[tokio::test]
async fn a_recording_that_fails_at_its_first_keyframe_stores_nothing_before_it() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        let unmuxed = Rig::with_muxer(Arc::new(AlwaysRecord), Arc::new(FewInits::new(0))).await;
        let ungated = Rig::new(Arc::new(NoKeyframes)).await;
        for rig in [unmuxed, ungated] {
            rig.run(params(codec, false), changed_session(codec, 25, 130))
                .await
                .unwrap_err();
            let recordings = rig.recordings().await;
            assert_eq!(recordings.len(), 1, "{codec:?}: {recordings:?}");
            assert_eq!(recordings[0].status, RecordingStatus::Failed);
            assert!(rig.stored(recordings[0].id).await.is_empty(), "{codec:?}");
        }
    }
}

/// Once the wait is over the frames held are footage: a keyframe with new
/// parameter sets ends their recording, and they stay in it even when the
/// next one cannot start.
#[tokio::test]
async fn a_change_after_the_wait_keeps_what_was_recorded_without_a_keyframe() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        for fails in [false, true] {
            let muxer: Arc<dyn SegmentMuxer> = if fails {
                Arc::new(FewInits::new(1))
            } else {
                Arc::new(Mp4SegmentMuxer::new())
            };
            let rig = Rig::with_muxer(Arc::new(AlwaysRecord), muxer).await;
            let result = rig
                .run(params(codec, false), changed_session(codec, 150, 300))
                .await;
            assert_eq!(result.is_err(), fails);
            let recordings = rig.recordings().await;
            assert_eq!(recordings.len(), 2);
            assert_eq!(recordings[0].status, RecordingStatus::Completed);
            assert_eq!(samples(&rig.stored(recordings[0].id).await), 150);
            let after = if fails { 0 } else { 150 };
            assert_eq!(samples(&rig.stored(recordings[1].id).await), after);
        }
    }
}

/// A gate that sees no motion in time, and reports some late, if at all,
/// while it judges frame `at`.
struct LateGate {
    at: Option<u32>,
    judged: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl MotionGate for LateGate {
    async fn decide(
        &self,
        _frame: &MediaFrame,
    ) -> Result<MotionDecision, falcon_media::StreamError> {
        self.judged
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(MotionDecision::Skip)
    }
    fn take_late_motion(&self) -> Option<Duration> {
        let judged = self.judged.load(std::sync::atomic::Ordering::SeqCst);
        (Some(judged) == self.at).then_some(Duration::ZERO)
    }
    fn name(&self) -> &'static str {
        "late"
    }
}

/// So does motion analysis reports late, while frames are still held.
#[tokio::test]
async fn late_motion_before_the_first_keyframe_marks_the_first_chunk() {
    let codec = VideoCodec::H264;
    for at in [Some(10), None] {
        for frames in [
            session(codec, Timestamp::now(), 25, 130),
            changed_session(codec, 25, 130),
        ] {
            let rig = Rig::new(Arc::new(LateGate {
                at,
                judged: std::sync::atomic::AtomicU32::new(0),
            }))
            .await;
            let stored = rig.record(params(codec, false), frames).await;
            let key = &stored[0].0.storage_key;
            let chunk = chunk_repo(&rig.pool).get(key).await.unwrap().unwrap();
            assert_eq!(chunk.motion, at.is_some());
        }
    }
}

/// A camera that is always joined 25 frames before a keyframe. The third
/// connection fails and ends the supervisor.
struct JoinedLate {
    camera_id: CameraId,
    connections: std::sync::atomic::AtomicU32,
    done: CancellationToken,
}

#[async_trait::async_trait]
impl CameraIngest for JoinedLate {
    fn camera_id(&self) -> CameraId {
        self.camera_id
    }
    async fn start(&self) -> Result<(StreamParameters, FrameStream), falcon_media::StreamError> {
        let earlier = self
            .connections
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if earlier >= 2 {
            self.done.cancel();
            return Err(falcon_media::StreamError::Ingest("done".into()));
        }
        let frames = session(VideoCodec::H264, Timestamp::now(), 25, 100);
        Ok((
            params(VideoCodec::H264, false),
            Box::pin(futures::stream::iter(frames.into_iter().map(Ok))),
        ))
    }
}

/// A reconnect, a restarted camera task and another server taking the camera
/// over each open a session, and each session is a recording that starts at
/// a keyframe.
#[tokio::test]
async fn every_way_into_a_session_starts_at_a_keyframe() {
    use crate::{BackoffConfig, CameraSupervisor, SupervisorConfig};

    let camera_id = CameraId::new();
    let (pool, media) = setup(camera_id).await;
    // The second task has a recorder of its own on the same database, as one
    // on another server has.
    for _ in 0..2 {
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let recorder = Recorder::new(
            RecorderConfig::defaults_for_camera(camera_id),
            media.clone(),
            Arc::new(Mp4SegmentMuxer::new()),
            Arc::new(AlwaysRecord),
            Arc::new(SqlxSegmentRepo::new(pool.clone())),
            chunk_repo(&pool),
            Arc::new(SqlxRecordingRepo::new(pool.clone())),
            bus.clone(),
        );
        let done = CancellationToken::new();
        CameraSupervisor::new(
            SupervisorConfig {
                camera_id,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(1),
                    max: Duration::from_millis(1),
                    multiplier: 1.0,
                },
                ..SupervisorConfig::default()
            },
            Arc::new(JoinedLate {
                camera_id,
                connections: std::sync::atomic::AtomicU32::new(0),
                done: done.clone(),
            }),
            Arc::new(recorder),
            Arc::new(SqlxCameraRepo::new(pool.clone())),
            bus,
            falcon_core::WallClock::shared(),
        )
        .run(done)
        .await
        .unwrap();
    }

    let recordings = SqlxRecordingRepo::new(pool.clone())
        .list_for_camera(camera_id, 100, 0)
        .await
        .unwrap();
    assert_eq!(recordings.len(), 4);
    for recording in recordings {
        let first = SqlxSegmentRepo::new(pool.clone())
            .list_for_recording(recording.id, 1, 0)
            .await
            .unwrap()
            .remove(0);
        assert!(first.is_keyframe_aligned, "{first:?}");
        assert!((first.duration_seconds - 2.0).abs() < 0.002, "{first:?}");
    }
}
