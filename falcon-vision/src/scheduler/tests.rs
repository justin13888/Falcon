use std::collections::VecDeque;

use falcon_core::{BroadcastEventBus, EventPayload, EventStream, HealthStatus};
use futures::FutureExt as _;

use super::*;
use crate::error::CvError;

/// Records every (camera, pts) handed to the motion gates.
#[derive(Default)]
struct RecordingSink {
    seen: Mutex<Vec<(CameraId, Duration)>>,
}

impl DecodedKeyframeSink for RecordingSink {
    fn keyframe_decoded(&self, camera_id: CameraId, pts: Duration, _image: &DynamicImage) {
        self.seen.lock().push((camera_id, pts));
    }
}

/// A decoder of H.264 only, as the CPU backend is, whose calls fail as
/// scripted: one entry per call, `false` for a failure, and success once the
/// script runs out.
#[derive(Default)]
struct ScriptedDecoder {
    script: Mutex<VecDeque<bool>>,
    /// Decodes attempted.
    calls: Mutex<usize>,
}

#[async_trait::async_trait]
impl KeyframeDecoder for ScriptedDecoder {
    async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
        *self.calls.lock() += 1;
        if self.script.lock().pop_front().unwrap_or(true) {
            Ok(DynamicImage::new_rgb8(4, 4))
        } else {
            Err(CvError::NalDecode("scripted decode failure"))
        }
    }
    fn supports(&self, codec: KeyframeCodec) -> bool {
        matches!(codec, KeyframeCodec::H264)
    }
    fn name(&self) -> &'static str {
        "scripted"
    }
}

struct Rig {
    scheduler: DetectionScheduler,
    decoder: Arc<ScriptedDecoder>,
    sink: Arc<RecordingSink>,
    events: EventStream,
    camera_id: CameraId,
}

/// A scheduler whose decodes go as `script` says, for one camera.
fn rig(script: impl IntoIterator<Item = bool>, decode_failure_threshold: u32) -> Rig {
    let bus: Arc<dyn falcon_core::EventBus> = Arc::new(BroadcastEventBus::new(64));
    let decoder = Arc::new(ScriptedDecoder {
        script: Mutex::new(script.into_iter().collect()),
        ..ScriptedDecoder::default()
    });
    let sink = Arc::new(RecordingSink::default());
    let events = bus.subscribe();
    Rig {
        scheduler: DetectionScheduler::new(
            decoder.clone(),
            sink.clone(),
            HealthRegistry::new(bus),
            decode_failure_threshold,
        ),
        decoder,
        sink,
        events,
        camera_id: CameraId::new(),
    }
}

/// When the keyframe at `index` was taken: a camera with a 100ms GOP.
fn pts(index: usize) -> Duration {
    Duration::from_millis(100) * u32::try_from(index).unwrap()
}

impl Rig {
    /// Run the scheduler over one keyframe of each of `codecs`.
    async fn run(&self, codecs: impl IntoIterator<Item = KeyframeCodec>) {
        let camera_id = self.camera_id;
        let keyframes: Vec<_> = codecs
            .into_iter()
            .enumerate()
            .map(|(i, codec)| SchedulerKeyframe {
                camera_id,
                codec,
                payload: bytes::Bytes::from_static(b"k"),
                pts: pts(i),
            })
            .collect();
        self.scheduler
            .run(futures::stream::iter(keyframes), CancellationToken::new())
            .await;
    }

    /// The media times the motion gates were handed, in order.
    fn seen(&self) -> Vec<Duration> {
        let seen = self.sink.seen.lock();
        assert!(seen.iter().all(|(camera, _)| *camera == self.camera_id));
        seen.iter().map(|(_, pts)| *pts).collect()
    }

    /// The camera's health changes since the last call. Publishing is
    /// synchronous, so all of them are already waiting.
    fn health(&mut self) -> Vec<HealthStatus> {
        let mut statuses = Vec::new();
        while let Some(Some(event)) = self.events.next().now_or_never() {
            if let EventPayload::SystemHealth(health) = event.payload {
                assert_eq!(health.component, format!("cv:camera:{}", self.camera_id));
                statuses.push(health.status);
            }
        }
        statuses
    }
}

use HealthStatus::{Degraded, Up};
use KeyframeCodec::{H264, H265};

/// Every keyframe of a short GOP is decoded and reaches the motion gates, in
/// order and with its media time: a gate that missed one could miss motion.
/// A camera Falcon can decode has no health event.
#[tokio::test]
async fn the_motion_gates_see_every_keyframe() {
    let mut rig = rig([], 3);
    rig.run([H264; 10]).await;
    assert_eq!(*rig.decoder.calls.lock(), 10);
    assert_eq!(rig.seen(), (0..10).map(pts).collect::<Vec<_>>());
    assert_eq!(rig.health(), []);
}

/// A keyframe that fails to decode never reaches the motion gates, which
/// diff decoded pixels, and the ones after it still do.
#[tokio::test]
async fn decode_failure_does_not_reach_the_motion_gates() {
    let mut rig = rig([false], 0);
    rig.run([H264; 2]).await;
    assert_eq!(rig.seen(), [pts(1)]);
    assert_eq!(rig.health(), [], "a threshold of 0 never degrades");
}

/// Crossing `decode_failure_threshold` consecutive decode failures publishes
/// exactly one `cv:camera:{id}` Degraded event, and the first successful
/// decode afterwards publishes exactly one Up.
#[tokio::test]
async fn consecutive_decode_failures_degrade_then_recover() {
    let mut rig = rig([false; 5], 3);
    rig.run([H264; 2]).await;
    assert_eq!(rig.health(), [], "below the threshold");
    rig.run([H264; 5]).await;
    assert_eq!(rig.health(), [Degraded, Up]);
}

/// The multi-instance `HealthSignal` defect (post-integration review):
/// the decode-failure path and the codec gate used to hold SEPARATE
/// `cv:camera:{id}` signal instances. The interleaving
/// `decode failures → unsupported codec → supported codec → decode
/// failures again` then published a double Degraded, a premature Up
/// (while decode was still failing), and finally swallowed the renewed
/// degradation forever. With one shared signal and per-path causes the
/// component publishes exactly Degraded, Up, Degraded.
#[tokio::test]
async fn decode_and_codec_paths_share_one_camera_signal() {
    let mut rig = rig([false, false, false, true, false, false, false], 3);
    // Three failures degrade; the H.265 keyframes never reach the decoder;
    // one success recovers; three more failures degrade again.
    rig.run([H264, H264, H264, H265, H265, H264, H264, H264, H264])
        .await;
    assert_eq!(rig.health(), [Degraded, Up, Degraded]);
}

/// `forget_camera` clears every per-camera map entry and recovers the
/// degradation this scheduler holds, so runtime camera removal leaves no
/// stale state behind.
#[tokio::test]
async fn forget_camera_clears_state_and_recovers_health() {
    let mut rig = rig([false, false, true], 2);
    rig.run([H264, H264, H264, H265]).await;
    assert!(!rig.scheduler.decode_health.lock().is_empty());
    assert!(!rig.scheduler.codec_exclusions.lock().is_empty());
    assert_eq!(rig.health(), [Degraded, Up, Degraded]);

    rig.scheduler.forget_camera(rig.camera_id);
    assert!(rig.scheduler.decode_health.lock().is_empty());
    assert!(rig.scheduler.codec_exclusions.lock().is_empty());
    assert_eq!(rig.health(), [Up], "the standing codec degradation, once");
}

/// A burst of H.265 keyframes against the CPU backend excludes the camera
/// exactly once — one Degraded event, no decode attempt, no decode failure
/// counted, though the burst is longer than `decode_failure_threshold` — and
/// H.264 keyframes from the same camera afterwards recover it and reach the
/// motion gates.
#[tokio::test]
async fn hevc_on_cpu_backend_is_excluded_once_then_h264_recovers() {
    let mut rig = rig([], 3);
    rig.run([H265, H265, H265, H265, H265, H264, H264]).await;
    assert_eq!(*rig.decoder.calls.lock(), 2, "only H.264 is decoded");
    assert_eq!(rig.seen(), [pts(5), pts(6)]);
    assert_eq!(rig.health(), [Degraded, Up]);
}

/// Every codec-gate skip is counted
/// (`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`), while the
/// `cv:camera:{id}` degradation fires exactly once — ongoing exclusion is
/// visible from metrics alone, but never a per-keyframe event storm.
#[test]
fn unsupported_codec_skips_are_counted_but_degrade_once() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let mut rig = rig([], 3);
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        rig.run([H265; 3]).now_or_never().unwrap();
    });

    let counters: Vec<_> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .map(|(key, _unit, _description, value)| {
            let key = key.key();
            let labels: Vec<_> = key
                .labels()
                .map(|l| (l.key().to_owned(), l.value().to_owned()))
                .collect();
            (key.name().to_owned(), labels, value)
        })
        .filter(|(name, ..)| name.starts_with("falcon_cv_"))
        .collect();
    assert_eq!(
        counters,
        [(
            "falcon_cv_unsupported_codec_keyframes_total".to_owned(),
            vec![
                ("camera".to_owned(), rig.camera_id.to_string()),
                ("codec".to_owned(), "h265".to_owned()),
            ],
            DebugValue::Counter(3),
        )],
        "every skip counts, and as nothing else"
    );
    assert_eq!(rig.health(), [Degraded]);
}
