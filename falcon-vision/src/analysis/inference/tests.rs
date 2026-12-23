#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::mpsc;

use super::*;

/// Identifies each crop by its width, records every batch's widths, and
/// blocks each call until the test releases it.
struct GatedDetector {
    batches: Mutex<Vec<Vec<u32>>>,
    release: Mutex<mpsc::Receiver<()>>,
    started: Mutex<mpsc::Sender<()>>,
    fail: bool,
}

impl BatchDetector for GatedDetector {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        let _ = self.started.lock().send(());
        let _ = self.release.lock().recv();
        self.batches
            .lock()
            .push(crops.iter().map(RgbImage::width).collect());
        if self.fail {
            return Err(CvError::Scheduler("boom".into()));
        }
        Ok(crops
            .iter()
            .map(|c| {
                vec![Detection {
                    label: format!("w{}", c.width()),
                    confidence: 0.9,
                    bbox: BoundingBox {
                        xmin: 1.0,
                        ymin: 2.0,
                        xmax: 3.0,
                        ymax: 4.0,
                    },
                }]
            })
            .collect())
    }
    fn input_size(&self) -> u32 {
        320
    }
    fn name(&self) -> &'static str {
        "gated"
    }
}

struct Harness {
    scheduler: InferenceScheduler,
    detector: Arc<GatedDetector>,
    release: mpsc::Sender<()>,
    started: mpsc::Receiver<()>,
}

fn harness(max_batch: usize, fail: bool) -> Harness {
    let (release_tx, release_rx) = mpsc::channel();
    let (started_tx, started_rx) = mpsc::channel();
    let detector = Arc::new(GatedDetector {
        batches: Mutex::new(Vec::new()),
        release: Mutex::new(release_rx),
        started: Mutex::new(started_tx),
        fail,
    });
    let scheduler = InferenceScheduler::start(
        detector.clone(),
        InferenceSchedulerConfig {
            max_batch,
            workers: 1,
        },
    )
    .unwrap();
    Harness {
        scheduler,
        detector,
        release: release_tx,
        started: started_rx,
    }
}

impl Harness {
    /// Wait for the worker to enter a detector call, then let it finish.
    fn step(&self) {
        self.started
            .recv_timeout(Duration::from_secs(5))
            .expect("worker started a batch");
        self.release.send(()).unwrap();
    }
}

fn crop(tag: u32, x: u32, y: u32) -> RegionCrop {
    RegionCrop {
        rect: PixelRect::new(x, y, tag, 8),
        frame: (640, 360),
        pixels: RgbImage::new(tag, 8),
    }
}

fn wait<T>(rx: oneshot::Receiver<T>) -> T {
    rx.blocking_recv().expect("reply sent")
}

#[test]
fn detections_come_back_in_frame_coordinates() {
    let h = harness(4, false);
    let camera = CameraId::new();
    let rx = h.scheduler.submit(camera, vec![crop(10, 100, 50)]);
    h.step();
    let outcome = wait(rx).unwrap();
    assert_eq!(outcome.detections.len(), 1);
    let b = outcome.detections[0].bbox;
    assert_eq!((b.xmin, b.ymin, b.xmax, b.ymax), (101.0, 52.0, 103.0, 54.0));
    assert_eq!(outcome.covered.len(), 1);
    assert_eq!(outcome.covered[0].xmin, 100.0);
}

/// Detects one object filling each crop.
struct FillsCrop;

impl BatchDetector for FillsCrop {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        let filling = |c: &RgbImage| Detection {
            label: "car".into(),
            confidence: 0.9,
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: c.width() as f32,
                ymax: c.height() as f32,
            },
        };
        Ok(crops.iter().map(|c| vec![filling(c)]).collect())
    }
    fn input_size(&self) -> u32 {
        320
    }
    fn name(&self) -> &'static str {
        "fills"
    }
}

/// adr/0059: an object a region's edge cuts off has its confidence capped,
/// told apart from one that ends at the frame's edge by the size of the
/// frame the region was cut from.
#[test]
fn a_cut_off_detection_is_capped_by_the_frame_it_came_from() {
    let scheduler =
        InferenceScheduler::start(Arc::new(FillsCrop), InferenceSchedulerConfig::default())
            .unwrap();
    let frame = YuvFrame::solid(640, 360, 0, Duration::ZERO);
    let cases = [
        ("cut on the right", PixelRect::new(0, 0, 320, 360), 0.6),
        ("cut at the bottom", PixelRect::new(0, 0, 640, 200), 0.6),
        ("cut on the left", PixelRect::new(320, 0, 320, 360), 0.6),
        ("cut at the top", PixelRect::new(0, 160, 640, 200), 0.6),
        ("the whole frame", PixelRect::new(0, 0, 640, 360), 0.9),
    ];
    for (name, rect, expected) in cases {
        let crops = vec![RegionCrop::cut(&frame, rect)];
        let outcome = wait(scheduler.submit(CameraId::new(), crops)).unwrap();
        assert_eq!(outcome.detections.len(), 1, "{name}");
        assert_eq!(outcome.detections[0].confidence, expected, "{name}");
    }
}

/// A camera with many regions cannot starve one with a single region: the
/// quiet camera's region rides in the first batch after the busy one's
/// first region.
#[test]
fn turns_are_round_robin_across_cameras() {
    let h = harness(2, false);
    let (busy, quiet, blocker) = (CameraId::new(), CameraId::new(), CameraId::new());
    // Occupy the worker so both submissions queue behind it.
    let first = h.scheduler.submit(blocker, vec![crop(99, 0, 0)]);
    h.started.recv_timeout(Duration::from_secs(5)).unwrap();
    let busy_rx = h
        .scheduler
        .submit(busy, (0..6).map(|_| crop(1, 0, 0)).collect());
    let quiet_rx = h.scheduler.submit(quiet, vec![crop(2, 0, 0)]);
    h.release.send(()).unwrap();
    wait(first).unwrap();
    h.step();
    wait(quiet_rx).unwrap();
    for _ in 0..3 {
        h.step();
    }
    let busy_outcome = wait(busy_rx).unwrap();
    assert_eq!(busy_outcome.detections.len(), 6);
    let batches = h.detector.batches.lock().clone();
    assert_eq!(batches[0], vec![99]);
    assert_eq!(
        batches[1],
        vec![1, 2],
        "quiet camera served in the first shared batch"
    );
}

/// Regions from different cameras waiting together share one call, up to
/// `max_batch`.
#[test]
fn waiting_regions_are_micro_batched() {
    let h = harness(3, false);
    let first = h.scheduler.submit(CameraId::new(), vec![crop(99, 0, 0)]);
    h.started.recv_timeout(Duration::from_secs(5)).unwrap();
    let rxs: Vec<_> = (1..=4)
        .map(|tag| h.scheduler.submit(CameraId::new(), vec![crop(tag, 0, 0)]))
        .collect();
    h.release.send(()).unwrap();
    wait(first).unwrap();
    h.step();
    h.step();
    for rx in rxs {
        wait(rx).unwrap();
    }
    let batches = h.detector.batches.lock().clone();
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[1].len(), 3);
    assert_eq!(batches[2].len(), 1);
}

#[test]
fn a_newer_frame_supersedes_a_waiting_one() {
    let h = harness(4, false);
    let camera = CameraId::new();
    let first = h.scheduler.submit(CameraId::new(), vec![crop(99, 0, 0)]);
    h.started.recv_timeout(Duration::from_secs(5)).unwrap();
    let stale = h.scheduler.submit(camera, vec![crop(1, 0, 0)]);
    let fresh = h.scheduler.submit(camera, vec![crop(2, 0, 0)]);
    assert_eq!(wait(stale).unwrap_err(), InferenceError::Superseded);
    h.release.send(()).unwrap();
    wait(first).unwrap();
    h.step();
    let outcome = wait(fresh).unwrap();
    assert_eq!(outcome.detections[0].label, "w2");
}

#[test]
fn a_failed_batch_fails_its_requests() {
    let h = harness(4, true);
    let rx = h.scheduler.submit(CameraId::new(), vec![crop(1, 0, 0)]);
    h.step();
    assert!(matches!(wait(rx), Err(InferenceError::Failed(_))));
}

#[test]
fn empty_submissions_resolve_at_once() {
    let h = harness(4, false);
    let outcome = wait(h.scheduler.submit(CameraId::new(), Vec::new())).unwrap();
    assert!(outcome.detections.is_empty());
}

#[test]
fn closing_resolves_waiting_requests() {
    let h = harness(4, false);
    let first = h.scheduler.submit(CameraId::new(), vec![crop(99, 0, 0)]);
    h.started.recv_timeout(Duration::from_secs(5)).unwrap();
    let waiting = h.scheduler.submit(CameraId::new(), vec![crop(1, 0, 0)]);
    h.scheduler.close();
    assert_eq!(wait(waiting).unwrap_err(), InferenceError::Closed);
    h.release.send(()).unwrap();
    // The in-flight request was dropped by close; its reply says so.
    assert_eq!(wait(first).unwrap_err(), InferenceError::Closed);
    let late = h.scheduler.submit(CameraId::new(), vec![crop(1, 0, 0)]);
    assert_eq!(wait(late).unwrap_err(), InferenceError::Closed);
}

/// Panics on a crop 13 pixels wide and detects nothing otherwise.
struct PanicsOnThirteen;

impl BatchDetector for PanicsOnThirteen {
    fn detect_batch(&self, crops: &[RgbImage]) -> Result<Vec<Vec<Detection>>, CvError> {
        assert!(
            crops.iter().all(|c| c.width() != 13),
            "detector panicked on purpose"
        );
        Ok(vec![Vec::new(); crops.len()])
    }
    fn input_size(&self) -> u32 {
        320
    }
    fn name(&self) -> &'static str {
        "panics"
    }
}

/// A detector panic fails only the batch it was running: that request
/// reports the panic, and the pool's thread lives on to serve the next.
#[test]
fn a_detector_panic_fails_only_its_batch() {
    let scheduler = InferenceScheduler::start(
        Arc::new(PanicsOnThirteen),
        InferenceSchedulerConfig {
            max_batch: 1,
            workers: 1,
        },
    )
    .unwrap();
    let failed = wait(scheduler.submit(CameraId::new(), vec![crop(13, 0, 0)]));
    assert!(
        matches!(&failed, Err(InferenceError::Failed(e)) if e.contains("detector panicked")),
        "{failed:?}"
    );
    let served = wait(scheduler.submit(CameraId::new(), vec![crop(5, 0, 0)]));
    assert!(served.unwrap().detections.is_empty());
}
