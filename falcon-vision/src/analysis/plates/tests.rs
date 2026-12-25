#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::VecDeque;

use falcon_core::{
    ActivityBucketRow, AudioEventRow, BroadcastEventBus, DetectionEventRow, DetectionSink,
    EventBus, EventPayload, FaceEnrollment, FaceGallery, FaceIdentity, FaceIdentityId,
    FaceMatchRow, FaceSightingRow, PortError, ReviewItemId, ReviewItemRow, ReviewSink, SegmentId,
    WallClock,
};
use futures::StreamExt as _;
use jiff::Timestamp;
use proptest::prelude::*;

use super::*;

/// Keeps the detections it is given and refuses nothing else.
#[derive(Default)]
struct Sink {
    rows: Mutex<Vec<DetectionEventRow>>,
}

#[async_trait]
impl DetectionSink for Sink {
    async fn insert_detection(&self, row: &DetectionEventRow) -> Result<(), PortError> {
        self.rows.lock().push(row.clone());
        Ok(())
    }
    async fn record_face_match(&self, _row: &FaceMatchRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn record_face_sighting(&self, _row: &FaceSightingRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn insert_sound_event(&self, _row: &AudioEventRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn record_activity(&self, _row: &ActivityBucketRow) -> Result<(), PortError> {
        Ok(())
    }
}

#[async_trait]
impl ReviewSink for Sink {
    async fn upsert_review_item(&self, _row: &ReviewItemRow) -> Result<(), PortError> {
        Ok(())
    }
    async fn close_open_review_items(
        &self,
        _camera_id: Option<CameraId>,
        _keep: Option<ReviewItemId>,
    ) -> Result<u64, PortError> {
        Ok(0)
    }
}

#[async_trait]
impl FaceGallery for Sink {
    async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, PortError> {
        Ok(Vec::new())
    }
    async fn get_identity(&self, _id: FaceIdentityId) -> Result<Option<FaceIdentity>, PortError> {
        Ok(None)
    }
}

/// How long one look by [`Script`] takes.
const LOOK: Duration = Duration::from_millis(10);

/// Reads what it is told to, one answer a look, then nothing; keeps the
/// width of every crop, which tells the vehicles apart.
#[derive(Default)]
struct Script {
    answers: Mutex<VecDeque<Result<Option<PlateRead>, CvError>>>,
    crops: Mutex<Vec<u32>>,
}

#[async_trait]
impl PlateReader for Script {
    async fn read_plate(&self, vehicle: RgbImage) -> Result<Option<PlateRead>, CvError> {
        self.crops.lock().push(vehicle.width());
        tokio::time::sleep(LOOK).await;
        self.answers.lock().pop_front().unwrap_or(Ok(None))
    }
    fn name(&self) -> &'static str {
        "script"
    }
}

fn read(text: &str, confidence: f32) -> Result<Option<PlateRead>, CvError> {
    Ok(Some(PlateRead {
        bbox: BoundingBox {
            xmin: 1.0,
            ymin: 2.0,
            xmax: 11.0,
            ymax: 5.0,
        },
        text: text.into(),
        confidence,
    }))
}

struct Bench {
    sink: Arc<Sink>,
    bus: Arc<BroadcastEventBus>,
    script: Arc<Script>,
    stack: PlateStack,
    watch: PlateWatch,
    moment: Moment,
}

impl Bench {
    fn new(answers: Vec<Result<Option<PlateRead>, CvError>>) -> Self {
        let script = Arc::new(Script {
            answers: Mutex::new(answers.into()),
            crops: Mutex::default(),
        });
        let rules = PlateRules {
            min_confidence: 0.9,
            match_frames: 2,
        };
        let sink = Arc::new(Sink::default());
        let bus = Arc::new(BroadcastEventBus::new(16));
        let stack = PlateStack::new(script.clone(), rules);
        let watch = PlateWatch::new(CameraId::new(), Some(stack.clone()), &outputs(&sink, &bus));
        Self {
            sink,
            bus,
            script,
            stack,
            watch,
            moment: Moment {
                at: Timestamp::now(),
                recording_id: None,
                segment_id: Some(SegmentId::new()),
                review_item_id: Some(ReviewItemId::new()),
            },
        }
    }

    /// Offer a frame with `tracked` in it, then let a look at it finish and
    /// the rest after it pass.
    async fn frame(&mut self, tracked: &[(u64, &str, u32)]) {
        self.offer(tracked);
        tokio::time::sleep(LOOK * (REST + 2)).await;
    }

    /// Offer a frame with `tracked` in it, as (track, label, width).
    fn offer(&mut self, tracked: &[(u64, &str, u32)]) {
        let frame = YuvFrame::solid(200, 100, 128, Duration::ZERO);
        self.watch.offer(
            &frame,
            self.moment,
            tracked.iter().map(|(t, l, w)| (*t, *l, vehicle(*w))),
        );
    }

    fn plates(&self) -> Vec<String> {
        let rows = self.sink.rows.lock();
        rows.iter().map(|r| r.plate.clone().unwrap()).collect()
    }
}

fn outputs(sink: &Arc<Sink>, bus: &Arc<BroadcastEventBus>) -> AnalysisOutputs {
    AnalysisOutputs {
        sink: sink.clone(),
        reviews: sink.clone(),
        gallery: sink.clone(),
        event_bus: bus.clone(),
        clock: WallClock::shared(),
        cursors: None,
        deferred: None,
        stills: None,
    }
}

/// A vehicle `width` wide at (20, 30).
fn vehicle(width: u32) -> BoundingBox {
    BoundingBox {
        xmin: 20.0,
        ymin: 30.0,
        xmax: 20.0 + width as f32,
        ymax: 80.0,
    }
}

const CAR: &[(u64, &str, u32)] = &[(1, "car", 60)];

/// adr/0080: a plate is reported once, when enough sure reads agree, with
/// where and when the frame that settled it was, and the vehicle is then left
/// alone.
#[tokio::test(start_paused = true)]
async fn a_plate_is_reported_once_when_sure_reads_agree() {
    let mut bench = Bench::new(vec![
        read("AB12CDE", 0.95),
        read("AB12CDE", 0.89),
        read("A812CDE", 0.91),
        Err(CvError::Scheduler("no".into())),
        Ok(None),
        read("AB12CDE", 0.92),
    ]);
    let mut events = bench.bus.subscribe();
    for looks in 0..6 {
        assert!(bench.plates().is_empty(), "after {looks} looks");
        bench.frame(CAR).await;
    }
    for _ in 0..5 {
        bench.frame(CAR).await;
    }

    let rows = bench.sink.rows.lock().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(bench.script.crops.lock().len(), 6);
    assert_eq!(rows[0].label, DetectionEventRow::LICENSE_PLATE);
    assert_eq!(rows[0].plate.as_deref(), Some("AB12CDE"));
    assert!((rows[0].confidence - 0.95).abs() < f32::EPSILON);
    assert_eq!(rows[0].bbox, [21.0, 32.0, 31.0, 35.0], "in the frame");
    assert_eq!(rows[0].occurred_at, bench.moment.at);
    assert_eq!(rows[0].segment_id, bench.moment.segment_id);
    assert_eq!(rows[0].review_item_id, bench.moment.review_item_id);

    let event = events.next().await.unwrap();
    assert_eq!(event.id, rows[0].id);
    assert!(
        !format!("{event:?}").contains("AB12CDE"),
        "the journal outlives footage, so it never holds the text"
    );
    assert!(matches!(event.payload, EventPayload::DetectionEvent(d)
        if d.label == DetectionEventRow::LICENSE_PLATE));
}

/// Only cars, trucks and buses are looked at, and the one looked at least
/// goes first, so an unreadable vehicle never holds a new one up.
#[tokio::test(start_paused = true)]
async fn the_vehicle_looked_at_least_goes_first() {
    let mut bench = Bench::new(Vec::new());
    bench
        .frame(&[(1, "person", 10), (2, "motorcycle", 20)])
        .await;
    assert!(bench.script.crops.lock().is_empty());

    for _ in 0..3 {
        bench.frame(&[(3, "truck", 30)]).await;
    }
    for _ in 0..4 {
        bench.frame(&[(3, "truck", 30), (4, "bus", 40)]).await;
    }
    assert_eq!(*bench.script.crops.lock(), [30, 30, 30, 40, 40, 40, 30]);
}

/// A parked vehicle nobody can read is looked at ever less.
#[tokio::test(start_paused = true)]
async fn an_unreadable_vehicle_is_looked_at_slowly_in_the_end() {
    let mut bench = Bench::new(Vec::new());
    let minute = Instant::now() + Duration::from_secs(60);
    while Instant::now() < minute {
        bench.frame(CAR).await;
    }
    let looks = bench.script.crops.lock().len();
    assert!((30..=33).contains(&looks), "{looks} looks in a minute");
}

/// A look at a vehicle that has left reports nothing, and a track that
/// comes after starts from nothing.
#[tokio::test(start_paused = true)]
async fn a_vehicle_that_left_is_forgotten() {
    let mut bench = Bench::new(vec![read("AB12CDE", 0.95), read("AB12CDE", 0.95)]);
    bench.frame(CAR).await;
    bench.offer(CAR);
    tokio::task::yield_now().await;
    bench.watch.lost(1);
    bench.frame(CAR).await;
    assert!(bench.plates().is_empty());
}

/// A stopping analyzer waits for the look that is running.
#[tokio::test(start_paused = true)]
async fn stopping_stores_the_look_that_is_running() {
    let mut bench = Bench::new(vec![read("AB12CDE", 0.95), read("AB12CDE", 0.95)]);
    bench.frame(CAR).await;
    bench.offer(CAR);
    let sink = bench.sink.clone();
    bench.watch.finish().await;
    assert_eq!(sink.rows.lock().len(), 1);
}

/// Cameras share one reader's time: while one looks, or rests after it, no
/// other starts.
#[tokio::test(start_paused = true)]
async fn cameras_share_one_pace() {
    let mut bench = Bench::new(Vec::new());
    let outputs = outputs(&bench.sink, &bench.bus);
    let mut other = PlateWatch::new(CameraId::new(), Some(bench.stack.clone()), &outputs);
    let frame = YuvFrame::solid(200, 100, 128, Duration::ZERO);
    let moment = bench.moment;
    let mut offer_other = || other.offer(&frame, moment, [(9, "car", vehicle(90))].into_iter());

    bench.offer(CAR);
    offer_other();
    tokio::time::sleep(LOOK * 2).await;
    offer_other();
    assert_eq!(*bench.script.crops.lock(), [60], "resting");
    tokio::time::sleep(LOOK * REST).await;
    offer_other();
    tokio::time::sleep(LOOK).await;
    assert_eq!(*bench.script.crops.lock(), [60, 90]);
}

/// Panics on its first look and reads a plate on every other.
#[derive(Default)]
struct Shaky {
    looks: Mutex<u32>,
}

#[async_trait]
impl PlateReader for Shaky {
    async fn read_plate(&self, _vehicle: RgbImage) -> Result<Option<PlateRead>, CvError> {
        let mut looks = self.looks.lock();
        *looks += 1;
        assert!(*looks > 1, "the first look panics");
        read("AB12CDE", 0.95)
    }
    fn name(&self) -> &'static str {
        "shaky"
    }
}

/// A reader that panics costs its look and nothing after it.
#[tokio::test(start_paused = true)]
async fn a_panicking_reader_does_not_stop_plate_reading() {
    let mut bench = Bench::new(Vec::new());
    let shaky = Arc::new(Shaky::default());
    bench.watch.stack = Some(PlateStack::new(shaky, bench.stack.rules));
    for _ in 0..3 {
        bench.frame(CAR).await;
    }
    assert_eq!(bench.plates(), ["AB12CDE"]);
}

proptest! {
    /// The CPU budget (adr/0080): however long looks take and however often
    /// frames come, looking takes at most a quarter of the time, but for the
    /// look that is not rested from yet.
    #[test]
    fn looks_take_at_most_a_quarter_of_the_time(
        steps in prop::collection::vec((0u64..400, 0u64..200), 1..100),
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let pace = Arc::new(Pace::default());
                let begin = Instant::now();
                let mut looked = Duration::ZERO;
                let mut last = Duration::ZERO;
                for (gap, takes) in steps {
                    tokio::time::advance(Duration::from_millis(gap)).await;
                    let Some(turn) = pace.take() else {
                        continue;
                    };
                    assert!(pace.take().is_none(), "one look at a time");
                    assert!(looked * (REST + 1) <= begin.elapsed());
                    last = Duration::from_millis(takes);
                    tokio::time::advance(last).await;
                    drop(turn);
                    looked += last;
                }
                assert!((looked - last) * (REST + 1) <= begin.elapsed());
            });
    }
}
