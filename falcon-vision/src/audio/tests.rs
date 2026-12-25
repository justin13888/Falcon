use falcon_core::{BroadcastEventBus, HealthSignal, WallClock};
use falcon_db::{AudioFilter, AudioRepo, Repositories};
use futures::stream;

use super::*;
use crate::pcm::G711Law;
use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::EventPayload;

fn sound(class: AudioClass, confidence: f32) -> SoundEvent {
    SoundEvent {
        class,
        confidence,
        offset: Duration::ZERO,
    }
}

/// A G.711 frame that fills one whole 4.8 s analysis buffer per push:
/// 8 kHz µ-law input doubles to 16 kHz, so 38 400+ input samples cover
/// the 76 800-sample buffer (plus resampler latency slack).
fn g711_frame(camera_id: CameraId) -> AnalyzerAudioFrame {
    AnalyzerAudioFrame {
        camera_id,
        payload: Bytes::from(vec![0x80u8; 48_000]),
        spec: AudioStreamSpec::G711 { law: G711Law::Ulaw },
    }
}

struct RecordingTriggerSpy {
    calls: Mutex<Vec<(CameraId, Duration)>>,
    armed_at: Mutex<Vec<Timestamp>>,
}

impl RecordingTriggerSpy {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            armed_at: Mutex::new(Vec::new()),
        }
    }
}

impl RecordingTrigger for RecordingTriggerSpy {
    fn force_open(&self, camera_id: CameraId, at: Timestamp, cooldown: Duration) {
        self.calls.lock().push((camera_id, cooldown));
        self.armed_at.lock().push(at);
    }
}

async fn analyzer_with(
    classifier: Arc<dyn AudioClassifier>,
    config: AudioAnalyzerConfig,
) -> (AudioAnalyzer, Arc<dyn AudioRepo>, Arc<dyn EventBus>) {
    let pool = falcon_db::Pool::connect_in_memory_for_tests()
        .await
        .unwrap();
    let bundle = Arc::new(Repositories::from_pool(pool));
    let repo: Arc<dyn AudioRepo> = bundle.audio.clone();
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let analyzer = AudioAnalyzer::new(config, classifier, bundle, bus.clone(), WallClock::shared());
    (analyzer, repo, bus)
}

/// S68 verify: classification produces debounced events, and the DB row
/// lands before the bus event (identity contract — the bus envelope
/// carries the persisted row's id).
#[tokio::test]
async fn events_persist_before_publish_and_share_identity() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![
        sound(AudioClass::GlassBreak, 0.9),
        sound(AudioClass::Speech, 0.8),
    ]));
    let (analyzer, repo, bus) = analyzer_with(
        classifier,
        AudioAnalyzerConfig {
            event_debounce: Duration::ZERO,
            ..AudioAnalyzerConfig::default()
        },
    )
    .await;
    let mut sub = bus.subscribe();
    let camera_id = CameraId::new();
    let frames = stream::iter(vec![g711_frame(camera_id)]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();

    let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
    assert_eq!(rows.len(), 2, "one row per accepted classification");

    let mut published = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::AudioEvent(a) = &evt.payload {
            published.push((evt.id, evt.at, a.class));
        }
    }
    assert_eq!(published.len(), 2);
    // Row-before-bus identity: every published envelope id/at pair is a
    // persisted row's id/occurred_at.
    for (id, at, class) in published {
        let row = rows.iter().find(|r| r.id == id).expect("row for event id");
        assert_eq!(row.occurred_at, at);
        assert_eq!(row.label, class.as_str());
    }
}

/// cv/audio.md D2: per-(camera, class) debounce — a continuous alarm
/// emits once per window, and a different class on the same camera is
/// not suppressed by it.
#[tokio::test]
async fn debounce_is_per_camera_class() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![
        sound(AudioClass::Alarm, 0.9),
        sound(AudioClass::Alarm, 0.85),
        sound(AudioClass::GlassBreak, 0.9),
    ]));
    let (analyzer, repo, _bus) = analyzer_with(
        classifier,
        AudioAnalyzerConfig {
            event_debounce: Duration::from_secs(60),
            ..AudioAnalyzerConfig::default()
        },
    )
    .await;
    let camera_id = CameraId::new();
    // Two full buffers: the second buffer's alarm + glass_break land
    // inside the debounce window.
    let frames = stream::iter(vec![g711_frame(camera_id), g711_frame(camera_id)]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();

    let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
    let alarms = rows.iter().filter(|r| r.label == "alarm").count();
    let glass = rows.iter().filter(|r| r.label == "glass_break").count();
    assert_eq!(alarms, 1, "the debounce collapses the alarm burst");
    assert_eq!(glass, 1, "a different class is not suppressed");
}

/// Step 3: events below `audio.confidence_threshold` never persist.
#[tokio::test]
async fn threshold_drops_low_confidence() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
        AudioClass::Speech,
        0.2,
    )]));
    let (analyzer, repo, _bus) = analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
    let frames = stream::iter(vec![g711_frame(CameraId::new())]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();
    assert!(
        repo.list(&AudioFilter::default(), 10, 0)
            .await
            .unwrap()
            .is_empty()
    );
}

/// S68 verify: a triggering class forces the gate open for
/// `audio.trigger_cooldown`; `speech` (not in `trigger_classes`) never
/// does.
#[tokio::test]
async fn trigger_fires_for_trigger_classes_only() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![
        sound(AudioClass::GlassBreak, 0.95),
        sound(AudioClass::Speech, 0.95),
    ]));
    let spy = Arc::new(RecordingTriggerSpy::new());
    let cooldown = Duration::from_secs(30);
    let (analyzer, _repo, _bus) = analyzer_with(
        classifier,
        AudioAnalyzerConfig {
            event_debounce: Duration::ZERO,
            trigger_cooldown: cooldown,
            ..AudioAnalyzerConfig::default()
        },
    )
    .await;
    let analyzer = analyzer.with_trigger(spy.clone());
    let camera_id = CameraId::new();
    let frames = stream::iter(vec![g711_frame(camera_id)]);
    let before = Timestamp::now();
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();
    let after = Timestamp::now();

    let calls = spy.calls.lock();
    assert_eq!(
        *calls,
        vec![(camera_id, cooldown)],
        "glass_break triggers once; speech never triggers"
    );
    // The window is armed on the wall clock that stamps frame
    // `received_at`, at the instant the event was emitted.
    let armed_at = spy.armed_at.lock();
    assert!(
        armed_at.iter().all(|at| (before..=after).contains(at)),
        "armed at {armed_at:?}, outside the run [{before}, {after}]"
    );
}

/// cv/audio.md D3 + deferred-write posture: a failing insert defers the
/// row, the event still publishes immediately, and the trigger still
/// fires — a DB outage can never stop a recording trigger.
#[tokio::test]
async fn insert_failure_defers_but_still_publishes_and_triggers() {
    let mut repo = falcon_core::MockDetectionSink::new();
    repo.expect_insert_sound_event().returning(|_| {
        Err(falcon_core::PortError::from_boxed(
            "synthetic outage".into(),
        ))
    });
    let repo: Arc<dyn DetectionSink> = Arc::new(repo);
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let queue = Arc::new(DeferredWriteQueue::new(
        8,
        Duration::from_secs(300),
        WallClock::shared(),
        Arc::new(HealthSignal::new("cv:persistence", bus.clone())),
        "audio-writes",
    ));
    let spy = Arc::new(RecordingTriggerSpy::new());
    let analyzer = AudioAnalyzer::new(
        AudioAnalyzerConfig {
            event_debounce: Duration::ZERO,
            ..AudioAnalyzerConfig::default()
        },
        Arc::new(StubAudioClassifier::new(vec![sound(
            AudioClass::Alarm,
            0.9,
        )])),
        repo,
        bus,
        WallClock::shared(),
    )
    .with_deferred_queue(queue.clone())
    .with_trigger(spy.clone());

    let camera_id = CameraId::new();
    let frames = stream::iter(vec![g711_frame(camera_id)]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(queue.depth(), 1, "the failed row is deferred, not lost");
    let mut published = 0;
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if matches!(evt.payload, EventPayload::AudioEvent(_)) {
            published += 1;
        }
    }
    assert_eq!(published, 1, "the event publishes despite the DB outage");
    assert_eq!(spy.calls.lock().len(), 1, "the trigger fires regardless");
}

/// A camera whose audio configuration the decoder rejects gets analysis
/// disabled with one WARN — later frames are ignored, nothing errors,
/// and other cameras are unaffected (cv/audio.md "PCM extraction").
#[tokio::test]
async fn unsupported_audio_config_disables_only_that_camera() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
        AudioClass::Alarm,
        0.9,
    )]));
    let (analyzer, repo, _bus) = analyzer_with(
        classifier,
        AudioAnalyzerConfig {
            event_debounce: Duration::ZERO,
            ..AudioAnalyzerConfig::default()
        },
    )
    .await;
    let bad_camera = CameraId::new();
    let good_camera = CameraId::new();
    let bad = AnalyzerAudioFrame {
        camera_id: bad_camera,
        payload: Bytes::from_static(b"junk"),
        spec: AudioStreamSpec::Aac {
            audio_specific_config: Bytes::from_static(&[0xff, 0xff, 0xff]),
        },
    };
    let frames = stream::iter(vec![bad.clone(), bad, g711_frame(good_camera)]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();

    let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].camera_id, good_camera);
}

/// cv/audio.md "Health": a camera streaming corrupt AAC degrades its
/// shared `cv:camera:{id}` component exactly once at
/// `decode_failure_threshold` consecutive failures — never an event per
/// frame — and the first successful decode afterwards recovers it. A
/// valid AudioSpecificConfig with junk access units exercises the
/// per-frame decode failure (not the build-time chain disable).
#[tokio::test]
async fn corrupt_aac_degrades_camera_health_once_and_success_recovers() {
    use falcon_core::{HealthStatus, SystemHealthEvent};

    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::default());
    let pool = falcon_db::Pool::connect_in_memory_for_tests()
        .await
        .unwrap();
    let repo = Arc::new(Repositories::from_pool(pool));
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
    let mut sub = bus.subscribe();
    let analyzer = AudioAnalyzer::new(
        AudioAnalyzerConfig {
            decode_failure_threshold: 3,
            ..AudioAnalyzerConfig::default()
        },
        classifier,
        repo,
        bus.clone(),
        WallClock::shared(),
    );

    let camera_id = CameraId::new();
    // AAC-LC, 44.1 kHz, stereo — a valid ASC, so the PCM chain builds
    // and each junk payload fails in `decode`, not at construction.
    let junk = AnalyzerAudioFrame {
        camera_id,
        payload: Bytes::from_static(&[0xde, 0xad]),
        spec: AudioStreamSpec::Aac {
            audio_specific_config: Bytes::from_static(&[0x12, 0x10]),
        },
    };
    let frames = stream::iter(vec![junk.clone(), junk.clone(), junk.clone(), junk]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();

    let mut statuses = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent {
            component, status, ..
        }) = evt.payload
        {
            assert_eq!(component, format!("cv:camera:{camera_id}"));
            statuses.push(status);
        }
    }
    assert_eq!(
        statuses,
        vec![HealthStatus::Degraded],
        "4 corrupt frames at threshold 3: exactly one Degraded, no storm"
    );

    // The first successful decode recovers the audio-decode cause.
    analyzer.note_audio_decode_success(camera_id);
    let mut recovered = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent { status, .. }) = evt.payload {
            recovered.push(status);
        }
    }
    assert_eq!(recovered, vec![HealthStatus::Up]);
}

/// `forget_camera` clears the per-camera PCM slot, debounce, and
/// decode-failure entries, recovering any standing degradation — no
/// stale analyzer state survives a runtime camera removal
/// (cv/pipeline.md).
#[tokio::test]
async fn forget_camera_clears_audio_state_and_recovers_health() {
    use falcon_core::{HealthStatus, SystemHealthEvent};

    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
        AudioClass::Alarm,
        0.9,
    )]));
    let (analyzer, _repo, bus) = analyzer_with(
        classifier,
        AudioAnalyzerConfig {
            event_debounce: Duration::from_secs(600),
            decode_failure_threshold: 1,
            ..AudioAnalyzerConfig::default()
        },
    )
    .await;
    let mut sub = bus.subscribe();
    let camera_id = CameraId::new();
    // One good G.711 buffer (arms the debounce + camera slot), then a
    // camera-slot-poisoning corrupt AAC camera is simulated by a direct
    // failure note (G.711 cannot fail; the AAC failure path is covered
    // above).
    let frames = stream::iter(vec![g711_frame(camera_id)]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();
    analyzer.note_audio_decode_failure(camera_id); // threshold 1 → Degraded
    assert!(!analyzer.cameras.lock().is_empty());
    assert!(!analyzer.last_emit.lock().is_empty());
    assert!(!analyzer.decode_failures.lock().is_empty());

    analyzer.forget_camera(camera_id);
    assert!(analyzer.cameras.lock().is_empty());
    assert!(analyzer.last_emit.lock().is_empty());
    assert!(analyzer.decode_failures.lock().is_empty());

    let mut statuses = Vec::new();
    while let Ok(Some(evt)) = tokio::time::timeout(
        Duration::from_millis(20),
        tokio_stream::StreamExt::next(&mut sub),
    )
    .await
    {
        if let EventPayload::SystemHealth(SystemHealthEvent { status, .. }) = evt.payload {
            statuses.push(status);
        }
    }
    assert_eq!(
        statuses,
        vec![HealthStatus::Degraded, HealthStatus::Up],
        "removal recovers the standing audio-decode degradation"
    );
}

/// No full buffer, no classify call: a camera whose audio stalls
/// mid-buffer produces no events (pcm.rs accumulate contract).
#[tokio::test]
async fn partial_buffer_never_classifies() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
        AudioClass::Alarm,
        0.9,
    )]));
    let (analyzer, repo, _bus) = analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
    let frames = stream::iter(vec![AnalyzerAudioFrame {
        camera_id: CameraId::new(),
        payload: Bytes::from(vec![0x80u8; 800]), // 0.1 s of G.711
        spec: AudioStreamSpec::G711 { law: G711Law::Ulaw },
    }]);
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();
    assert!(
        repo.list(&AudioFilter::default(), 10, 0)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Completes no classification until `cameras` of them are in flight
/// at once.
struct RendezvousClassifier {
    barrier: tokio::sync::Barrier,
}

#[async_trait]
impl AudioClassifier for RendezvousClassifier {
    async fn classify(
        &self,
        _camera_id: CameraId,
        _pcm: &[f32],
    ) -> Result<Vec<SoundEvent>, CvError> {
        self.barrier.wait().await;
        Ok(vec![sound(AudioClass::Alarm, 0.9)])
    }
    fn classes(&self) -> &[AudioClass] {
        &AudioClass::ALL
    }
    fn name(&self) -> &'static str {
        "rendezvous"
    }
}

/// Buffers from different cameras classify concurrently, so a batching
/// classifier sees them together. A serial analyzer deadlocks here: the
/// first camera's classification waits for the second's.
#[tokio::test]
async fn cameras_classify_concurrently_and_every_buffer_emits() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(RendezvousClassifier {
        barrier: tokio::sync::Barrier::new(2),
    });
    let (analyzer, repo, _bus) = analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
    let (a, b) = (CameraId::new(), CameraId::new());
    let frames = stream::iter(vec![g711_frame(a), g711_frame(b)]);
    tokio::time::timeout(
        Duration::from_secs(10),
        analyzer.run(frames, CancellationToken::new()),
    )
    .await
    .expect("both cameras' buffers must be in flight together")
    .unwrap();
    let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
    let mut cameras: Vec<CameraId> = rows.iter().map(|r| r.camera_id).collect();
    cameras.sort_unstable();
    let mut expected = vec![a, b];
    expected.sort_unstable();
    assert_eq!(cameras, expected, "each camera's buffer emits once");
}

/// Records the most classifications ever running at once; each one
/// holds for a while so that, unbounded, every ready frame would be in
/// flight together.
#[derive(Default)]
struct PeakClassifier {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl AudioClassifier for PeakClassifier {
    async fn classify(
        &self,
        _camera_id: CameraId,
        _pcm: &[f32],
    ) -> Result<Vec<SoundEvent>, CvError> {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.active.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(now, SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.active.fetch_sub(1, SeqCst);
        Ok(vec![sound(AudioClass::Alarm, 0.9)])
    }
    fn classes(&self) -> &[AudioClass] {
        &AudioClass::ALL
    }
    fn name(&self) -> &'static str {
        "peak"
    }
}

/// Backpressure: once `max_in_flight` buffers are classifying, frame
/// intake waits for one to finish instead of growing the in-flight set,
/// and every buffer still emits.
#[tokio::test]
async fn intake_waits_once_the_in_flight_limit_is_reached() {
    let classifier = Arc::new(PeakClassifier::default());
    let (mut analyzer, repo, _bus) =
        analyzer_with(classifier.clone(), AudioAnalyzerConfig::default()).await;
    analyzer.max_in_flight = 2;
    let cameras: Vec<CameraId> = (0..6).map(|_| CameraId::new()).collect();
    let frames = stream::iter(cameras.iter().map(|c| g711_frame(*c)).collect::<Vec<_>>());
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        classifier.peak.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the limit is reached and never exceeded"
    );
    let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
    assert_eq!(rows.len(), cameras.len(), "no buffer is lost by waiting");
}

/// The analyzer drains classifications still in flight when the frame
/// stream ends, so the last buffer's events are not lost.
#[tokio::test]
async fn stream_end_drains_in_flight_classifications() {
    let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
        AudioClass::Alarm,
        0.9,
    )]));
    let (analyzer, repo, _bus) = analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
    let cameras: Vec<CameraId> = (0..5).map(|_| CameraId::new()).collect();
    let frames = stream::iter(cameras.iter().map(|c| g711_frame(*c)).collect::<Vec<_>>());
    analyzer
        .run(frames, CancellationToken::new())
        .await
        .unwrap();
    let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
    assert_eq!(rows.len(), cameras.len());
}
