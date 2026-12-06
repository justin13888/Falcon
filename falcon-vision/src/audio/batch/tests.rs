#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::sync::mpsc;
use std::time::Duration;

use proptest::prelude::*;

use super::*;

/// What the scorer does on a call.
#[derive(Debug, Clone, Copy)]
enum Behaviour {
    Score,
    Fail,
    Panic,
    WrongCount,
}

/// Blocks each scorer call until the test releases it.
struct Gate {
    release: Mutex<mpsc::Receiver<()>>,
    started: Mutex<mpsc::Sender<()>>,
}

/// Scores each window as a pure function of its samples, records the
/// first sample of every window of every batch (tests tag a camera's audio
/// with a constant level), and optionally blocks each call until released.
struct FakeScorer {
    framing: YamnetConfig,
    batches: Mutex<Vec<Vec<f32>>>,
    script: Mutex<VecDeque<Behaviour>>,
    gate: Option<Gate>,
}

fn score_window(window: &[f32]) -> ClassScores {
    let mean = window.iter().map(|s| s.abs()).sum::<f32>() / window.len().max(1) as f32;
    let first = window.first().copied().unwrap_or(0.0).abs();
    [
        (AudioClass::SharpSound, mean),
        (AudioClass::Alarm, 1.0 - mean),
        (AudioClass::GlassBreak, (mean * 7.0).fract()),
        (AudioClass::Speech, first),
    ]
}

impl BatchAudioScorer for FakeScorer {
    fn score_batch(&self, windows: &[Vec<f32>]) -> Result<Vec<ClassScores>, CvError> {
        if let Some(gate) = &self.gate {
            let _ = gate.started.lock().send(());
            let _ = gate.release.lock().recv();
        }
        self.batches
            .lock()
            .push(windows.iter().map(|w| w[0]).collect());
        match self.script.lock().pop_front().unwrap_or(Behaviour::Score) {
            Behaviour::Score => Ok(windows.iter().map(|w| score_window(w)).collect()),
            Behaviour::Fail => Err(CvError::Scheduler("boom".into())),
            Behaviour::Panic => panic!("scorer panicked"),
            Behaviour::WrongCount => Ok(Vec::new()),
        }
    }

    fn framing(&self) -> &YamnetConfig {
        &self.framing
    }

    fn name(&self) -> &'static str {
        "fake"
    }
}

/// Small windows so buffers stay short: 4-sample windows, 2-sample hop.
fn framing() -> YamnetConfig {
    YamnetConfig {
        sample_rate: 100,
        window_samples: 4,
        hop_samples: 2,
        confidence_threshold: 0.3,
    }
}

struct Harness {
    scheduler: AudioBatchScheduler,
    scorer: Arc<FakeScorer>,
    release: Option<mpsc::Sender<()>>,
    started: Option<mpsc::Receiver<()>>,
}

impl Harness {
    fn new(config: AudioBatchConfig, gated: bool, script: Vec<Behaviour>) -> Self {
        let (release_tx, release_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let scorer = Arc::new(FakeScorer {
            framing: framing(),
            batches: Mutex::new(Vec::new()),
            script: Mutex::new(script.into()),
            gate: gated.then(|| Gate {
                release: Mutex::new(release_rx),
                started: Mutex::new(started_tx),
            }),
        });
        let scheduler = AudioBatchScheduler::start(scorer.clone(), config).unwrap();
        Self {
            scheduler,
            scorer,
            release: gated.then_some(release_tx),
            started: gated.then_some(started_rx),
        }
    }

    /// Wait until the scorer is inside a call.
    fn wait_started(&self) {
        self.started
            .as_ref()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("scorer call started");
    }

    /// Let `n` scorer calls through.
    fn release(&self, n: usize) {
        for _ in 0..n {
            self.release.as_ref().unwrap().send(()).unwrap();
        }
    }

    fn batches(&self) -> Vec<Vec<f32>> {
        self.scorer.batches.lock().clone()
    }
}

/// The reference: every window of `pcm` scored in a run of its own.
fn one_window_at_a_time(scorer: &dyn BatchAudioScorer, pcm: &[f32]) -> Vec<SoundEvent> {
    let framing = scorer.framing();
    framing
        .window_starts(pcm.len())
        .flat_map(|start| {
            let window = pcm[start..start + framing.window_samples].to_vec();
            let scores = scorer.score_batch(&[window]).unwrap();
            framing.window_events(start, &scores[0])
        })
        .collect()
}

fn recv(
    rx: oneshot::Receiver<Result<Vec<SoundEvent>, AudioBatchError>>,
) -> Result<Vec<SoundEvent>, AudioBatchError> {
    rx.blocking_recv().expect("scheduler replied")
}

/// A buffer of `windows` full windows at a constant level.
fn level(level: f32, windows: usize) -> Vec<f32> {
    vec![level; 4 + 2 * windows.saturating_sub(1)]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// However buffers from however many cameras end up batched together,
    /// every buffer classifies exactly as its windows run one at a time.
    #[test]
    fn batched_classification_matches_one_window_at_a_time(
        buffers in prop::collection::vec(
            (0usize..4, prop::collection::vec(-1.0f32..1.0, 0..24)),
            1..12,
        ),
        max_batch in 1usize..12,
    ) {
        let harness = Harness::new(
            AudioBatchConfig { max_batch, max_pending_per_camera: 16 },
            false,
            Vec::new(),
        );
        let cameras: Vec<CameraId> = (0..4).map(|_| CameraId::new()).collect();
        let pending: Vec<_> = buffers
            .iter()
            .map(|(camera, pcm)| harness.scheduler.submit(cameras[*camera], pcm))
            .collect();
        for ((_, pcm), rx) in buffers.iter().zip(pending) {
            let batched = recv(rx).unwrap();
            prop_assert_eq!(batched, one_window_at_a_time(harness.scorer.as_ref(), pcm));
        }
        for batch in harness.batches() {
            prop_assert!(!batch.is_empty() && batch.len() <= max_batch);
        }
    }
}

/// Windows from every waiting camera share one run, taken one per camera
/// per turn, so a camera with more audio waiting cannot starve the others.
#[test]
fn waiting_cameras_share_runs_round_robin() {
    let harness = Harness::new(
        AudioBatchConfig {
            max_batch: 4,
            max_pending_per_camera: 4,
        },
        true,
        Vec::new(),
    );
    // A one-window buffer occupies the scorer while the others queue.
    let plug = harness.scheduler.submit(CameraId::new(), &level(0.9, 1));
    harness.wait_started();
    let (a, b, c) = (CameraId::new(), CameraId::new(), CameraId::new());
    let ra = harness.scheduler.submit(a, &level(0.1, 6));
    let rb = harness.scheduler.submit(b, &level(0.2, 1));
    let rc = harness.scheduler.submit(c, &level(0.3, 2));
    harness.release(16);
    recv(plug).unwrap();
    for rx in [ra, rb, rc] {
        recv(rx).unwrap();
    }
    let batches = harness.batches();
    assert_eq!(batches[0], vec![0.9]);
    assert_eq!(
        batches[1],
        vec![0.1, 0.2, 0.3, 0.1],
        "one window per camera per turn"
    );
    assert_eq!(batches[2], vec![0.3, 0.1, 0.1, 0.1]);
    assert_eq!(batches[3], vec![0.1]);
}

/// A camera over its pending limit sheds its oldest buffer not yet
/// started; the started one and the newest still classify.
#[test]
fn a_full_camera_sheds_its_oldest_unstarted_buffer() {
    let harness = Harness::new(
        AudioBatchConfig {
            max_batch: 4,
            max_pending_per_camera: 2,
        },
        true,
        Vec::new(),
    );
    let camera = CameraId::new();
    let first = harness.scheduler.submit(camera, &level(0.5, 1));
    harness.wait_started();
    let second = harness.scheduler.submit(camera, &level(0.5, 1));
    let third = harness.scheduler.submit(camera, &level(0.5, 1));
    assert_eq!(recv(second), Err(AudioBatchError::Shed));
    harness.release(4);
    assert!(recv(first).is_ok());
    assert!(recv(third).is_ok());
}

/// When every pending buffer has started, the new one is the one shed.
#[test]
fn a_full_camera_of_started_buffers_sheds_the_new_one() {
    let harness = Harness::new(
        AudioBatchConfig {
            max_batch: 4,
            max_pending_per_camera: 1,
        },
        true,
        Vec::new(),
    );
    let camera = CameraId::new();
    let first = harness.scheduler.submit(camera, &level(0.5, 1));
    harness.wait_started();
    let second = harness.scheduler.submit(camera, &level(0.5, 1));
    assert_eq!(recv(second), Err(AudioBatchError::Shed));
    harness.release(1);
    assert!(recv(first).is_ok());
}

/// A failing, panicking or miscounting scorer fails the buffers of that
/// batch only; the scheduler serves the next buffer.
#[test]
fn a_failed_batch_fails_its_buffers_and_the_scheduler_recovers() {
    for behaviour in [Behaviour::Fail, Behaviour::Panic, Behaviour::WrongCount] {
        let harness = Harness::new(AudioBatchConfig::default(), false, vec![behaviour]);
        let failed = harness.scheduler.submit(CameraId::new(), &level(0.5, 3));
        assert!(
            matches!(recv(failed), Err(AudioBatchError::Failed(_))),
            "{behaviour:?} must fail the buffer"
        );
        let next = harness.scheduler.submit(CameraId::new(), &level(0.5, 3));
        // Three windows, each clearing the threshold in all four classes.
        assert_eq!(recv(next).unwrap().len(), 3 * 4, "{behaviour:?}");
    }
}

/// A buffer with no full window never reaches the scorer.
#[test]
fn a_buffer_without_a_full_window_resolves_empty_at_once() {
    let harness = Harness::new(AudioBatchConfig::default(), false, Vec::new());
    let rx = harness.scheduler.submit(CameraId::new(), &[0.5; 3]);
    assert_eq!(recv(rx), Ok(Vec::new()));
    assert!(harness.batches().is_empty());
}

/// Closing resolves waiting buffers and refuses new ones.
#[test]
fn close_resolves_pending_and_refuses_new_buffers() {
    let harness = Harness::new(AudioBatchConfig::default(), true, Vec::new());
    let running = harness.scheduler.submit(CameraId::new(), &level(0.5, 1));
    harness.wait_started();
    let waiting = harness.scheduler.submit(CameraId::new(), &level(0.5, 1));
    harness.scheduler.close();
    assert_eq!(recv(running), Err(AudioBatchError::Closed));
    assert_eq!(recv(waiting), Err(AudioBatchError::Closed));
    let after = harness.scheduler.submit(CameraId::new(), &level(0.5, 1));
    assert_eq!(recv(after), Err(AudioBatchError::Closed));
    harness.release(1);
}

/// The scheduler is an `AudioClassifier`: the analyzer uses it unchanged.
#[tokio::test]
async fn classify_resolves_through_the_scheduler() {
    let harness = Harness::new(AudioBatchConfig::default(), false, vec![Behaviour::Fail]);
    let classifier: &dyn AudioClassifier = &harness.scheduler;
    let pcm = level(0.5, 2);
    assert!(matches!(
        classifier.classify(CameraId::new(), &pcm).await,
        Err(CvError::Scheduler(_))
    ));
    let events = classifier.classify(CameraId::new(), &pcm).await.unwrap();
    assert_eq!(
        events,
        one_window_at_a_time(harness.scorer.as_ref(), &pcm),
        "classify through the scheduler matches one window at a time"
    );
    assert_eq!(classifier.name(), "fake");
}
