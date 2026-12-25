#![allow(clippy::unwrap_used)]

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    BroadcastEventBus, DetectionSink, Event, EventBus as _, EventPayload, EventStream,
    FaceEnrollment, FaceEnrollmentId, FaceIdentity, FaceIdentityId, HealthSignal,
    MockDetectionSink, MockFaceGallery, MockFaceMemory, MockReviewSink, PortError, WallClock,
};
use futures::StreamExt as _;
use image::DynamicImage;
use parking_lot::Mutex;

use super::*;
use crate::analysis::FaceRules;
use crate::analysis::frame::YuvFrame;
use crate::deferred::DeferredWriteQueue;
use crate::error::CvError;
use crate::face::{FaceDetection, FaceDetector, FaceEmbedder};
use crate::matcher::{CosineFaceMatcher, MatchRules};
use std::sync::Arc;

const ALICE: [f32; 3] = [1.0, 0.0, 0.0];
const STRANGER: [f32; 3] = [0.0, 0.0, 1.0];
/// Between the two thresholds of [`MatchRules::default`] to Alice.
const BLURRED: [f32; 3] = [0.4, 0.0, 0.916_515];

/// What the models make of the next look.
#[derive(Clone, Copy)]
enum View {
    /// A usable face with this embedding.
    Face([f32; 3]),
    /// A face too doubtful to recognise anybody by.
    Doubtful,
    /// No face.
    Back,
    /// The detector panics.
    Panic,
}

/// What reading the matched person's name comes to.
#[derive(Clone, Copy)]
enum Name {
    Alice,
    /// They were deleted; the matcher does not know yet.
    Deleted,
    /// The database is down.
    Unread,
}

/// Both face models, showing whatever [`View`] is set.
struct Models {
    view: Mutex<View>,
    looks: Mutex<u32>,
}

#[async_trait]
impl FaceDetector for Models {
    async fn detect_faces(&self, _: DynamicImage) -> Result<Vec<FaceDetection>, CvError> {
        *self.looks.lock() += 1;
        let confidence = match *self.view.lock() {
            View::Face(_) => 0.9,
            View::Doubtful => 0.5,
            View::Back => return Ok(Vec::new()),
            View::Panic => panic!("a model bug"),
        };
        Ok(vec![FaceDetection {
            bbox: BoundingBox {
                xmin: 10.0,
                ymin: 10.0,
                xmax: 60.0,
                ymax: 60.0,
            },
            confidence,
            landmarks: Some([
                [25.0, 25.0],
                [45.0, 25.0],
                [35.0, 35.0],
                [27.0, 47.0],
                [43.0, 47.0],
            ]),
        }])
    }
    fn name(&self) -> &'static str {
        "models"
    }
}

#[async_trait]
impl FaceEmbedder for Models {
    async fn embed(&self, _: DynamicImage) -> Result<FaceEmbedding, CvError> {
        match *self.view.lock() {
            View::Face(embedding) => Ok(embedding.to_vec()),
            _ => panic!("embedded a face that is not usable"),
        }
    }
    fn dimension(&self) -> usize {
        3
    }
    fn name(&self) -> &'static str {
        "models"
    }
}

/// A [`FaceWatch`] over fixed embeddings with Alice enrolled.
struct Rig {
    watch: FaceWatch,
    models: Arc<Models>,
    matcher: Arc<CosineFaceMatcher>,
    enrolled: Arc<Mutex<Vec<FaceEnrollment>>>,
    alice: FaceIdentityId,
    name: Arc<Mutex<Name>>,
    rows: Arc<Mutex<Vec<FaceSightingRow>>>,
    matches: Arc<Mutex<Vec<FaceIdentityId>>>,
    kept: Arc<Mutex<Vec<(UnassignedFace, Bytes)>>>,
    events: EventStream,
    /// The camera's open review item.
    item: ReviewItemId,
    /// Media time of the next look, in milliseconds.
    pts: u64,
}

fn enrollment(identity_id: FaceIdentityId, embedding: &[f32]) -> FaceEnrollment {
    FaceEnrollment {
        id: FaceEnrollmentId::new(),
        identity_id,
        embedding: embedding.to_vec(),
        source_storage_key: None,
        created_at: Timestamp::now(),
    }
}

impl Rig {
    async fn new(remember: bool) -> Self {
        let alice = FaceIdentityId::new();
        let enrolled = Arc::new(Mutex::new(vec![enrollment(alice, &ALICE)]));
        let mut gallery = MockFaceGallery::new();
        gallery.expect_list_enrollments().returning({
            let enrolled = enrolled.clone();
            move || Ok(enrolled.lock().clone())
        });
        let name = Arc::new(Mutex::new(Name::Alice));
        gallery.expect_get_identity().returning({
            let name = Arc::clone(&name);
            move |id| match *name.lock() {
                Name::Alice => Ok(Some(FaceIdentity {
                    id,
                    name: "Alice".into(),
                    description: None,
                    created_at: Timestamp::now(),
                    updated_at: Timestamp::now(),
                })),
                Name::Deleted => Ok(None),
                Name::Unread => Err(PortError::new(std::io::Error::other("database down"))),
            }
        });
        let gallery = Arc::new(gallery);
        let matcher = Arc::new(CosineFaceMatcher::new(
            gallery.clone(),
            MatchRules::default(),
        ));
        crate::face::FaceMatcher::refresh(&*matcher).await.unwrap();

        let (rows, matches, kept) = (Arc::default(), Arc::default(), Arc::default());
        let mut sink = MockDetectionSink::new();
        sink.expect_record_face_sighting().returning({
            let rows: Arc<Mutex<Vec<FaceSightingRow>>> = Arc::clone(&rows);
            move |row| {
                rows.lock().push(row.clone());
                Ok(())
            }
        });
        sink.expect_record_face_match().returning({
            let matches: Arc<Mutex<Vec<FaceIdentityId>>> = Arc::clone(&matches);
            move |row| {
                matches.lock().push(row.identity_id);
                Ok(())
            }
        });
        let mut memory = MockFaceMemory::new();
        memory.expect_remember().returning({
            let kept: Arc<Mutex<Vec<(UnassignedFace, Bytes)>>> = Arc::clone(&kept);
            move |face, jpeg| {
                kept.lock().push((face.clone(), jpeg));
                Ok(())
            }
        });

        let bus = Arc::new(BroadcastEventBus::new(64));
        let events = bus.subscribe();
        let outputs = AnalysisOutputs {
            sink: Arc::new(sink),
            reviews: Arc::new(MockReviewSink::new()),
            gallery,
            event_bus: bus,
            clock: WallClock::shared(),
            cursors: None,
            deferred: None,
            stills: None,
        };
        let models = Arc::new(Models {
            view: Mutex::new(View::Back),
            looks: Mutex::new(0),
        });
        let stack = FaceStack {
            detector: models.clone(),
            embedder: models.clone(),
            matcher: matcher.clone(),
            rules: FaceRules {
                min_sharpness: 0.0,
                ..FaceRules::default()
            },
            memory: remember.then(|| Arc::new(memory) as _),
        };
        Self {
            watch: FaceWatch::start(CameraId::new(), Some(stack), &outputs),
            models,
            matcher,
            enrolled,
            alice,
            name,
            rows,
            matches,
            kept,
            events,
            item: ReviewItemId::new(),
            pts: 0,
        }
    }

    /// Look once at person `track`, 100 ms after the last look, and wait for
    /// it to be over.
    async fn look(&mut self, track: u64, view: View) {
        *self.models.view.lock() = view;
        self.offer(track);
        let over = self.watch.idle.acquire().await.unwrap();
        drop(over);
    }

    /// Offer a frame with person `track` in it, 100 ms after the last one.
    fn offer(&mut self, track: u64) {
        self.pts += 100;
        let frame = YuvFrame::solid(160, 120, 90, Duration::from_millis(self.pts));
        let moment = Moment {
            at: Timestamp::now(),
            recording_id: None,
            segment_id: None,
            review_item_id: Some(self.item),
        };
        let person = BoundingBox {
            xmin: 20.0,
            ymin: 10.0,
            xmax: 120.0,
            ymax: 110.0,
        };
        self.watch
            .offer(&frame, moment, std::iter::once((track, person)));
    }

    fn labels(&self) -> Vec<FaceLabel> {
        self.rows.lock().iter().map(|row| row.label).collect()
    }
}

/// adr/0074: a face is recorded and announced at first sight, though nobody
/// is recognised by it and nothing about it is usable.
#[tokio::test]
async fn a_face_nobody_can_recognise_is_still_seen() {
    let mut rig = Rig::new(true).await;
    rig.look(1, View::Doubtful).await;
    assert_eq!(rig.labels(), [FaceLabel::CantTell]);
    rig.look(1, View::Doubtful).await;
    let row = rig.rows.lock().first().cloned().unwrap();
    assert_eq!(row.bbox, [30.0, 20.0, 80.0, 70.0], "in frame pixels");
    assert!(row.review_item_id.is_some());

    let Event { payload, .. } = rig.events.next().await.unwrap();
    let EventPayload::FaceSeen(seen) = payload else {
        panic!("{payload:?}");
    };
    assert_eq!((seen.sighting, seen.identity_name), (row, None));

    rig.watch.finish().await;
    assert_eq!(rig.rows.lock().len(), 1, "one sighting a person");
    assert!(rig.kept.lock().is_empty(), "nothing to enroll from");
}

/// Three frames that agree name a person; the first two do not.
#[tokio::test]
async fn a_name_takes_several_frames() {
    let mut rig = Rig::new(true).await;
    for expected in [
        vec![FaceLabel::CantTell],
        vec![FaceLabel::CantTell],
        vec![FaceLabel::CantTell, FaceLabel::Known],
        vec![FaceLabel::CantTell, FaceLabel::Known],
    ] {
        rig.look(1, View::Face(ALICE)).await;
        assert_eq!(rig.labels(), expected);
    }
    let known = rig.rows.lock().last().cloned().unwrap();
    assert_eq!(known.identity_id, Some(rig.alice));
    assert_eq!(*rig.matches.lock(), [rig.alice]);
    assert_eq!(*rig.models.looks.lock(), 3, "a known person is left alone");

    // The two states of the sighting are two events.
    let mut ids = Vec::new();
    for name in [None, Some("Alice".to_owned())] {
        let event = rig.events.next().await.unwrap();
        ids.push(event.id);
        let EventPayload::FaceSeen(seen) = event.payload else {
            panic!("{:?}", event.payload);
        };
        assert_eq!((seen.sighting.id, seen.identity_name), (known.id, name));
    }
    assert_ne!(ids.first(), ids.last());

    rig.watch.finish().await;
    assert!(rig.kept.lock().is_empty(), "nobody known is kept");
}

/// Somebody deleted while in view is not named, matched or kept: deleting
/// them is to forget them.
#[tokio::test]
async fn a_person_deleted_while_in_view_is_not_named() {
    let mut rig = Rig::new(true).await;
    *rig.name.lock() = Name::Deleted;
    for _ in 0..4 {
        rig.look(1, View::Face(ALICE)).await;
    }
    assert_eq!(rig.labels(), [FaceLabel::CantTell]);
    assert!(rig.matches.lock().is_empty());
    rig.watch.finish().await;
    assert!(rig.kept.lock().is_empty());
}

/// A name that cannot be read costs the name, not who it is.
#[tokio::test]
async fn a_known_person_whose_name_cannot_be_read_is_still_known() {
    let mut rig = Rig::new(false).await;
    *rig.name.lock() = Name::Unread;
    for _ in 0..3 {
        rig.look(1, View::Face(ALICE)).await;
    }
    let known = rig.rows.lock().last().cloned().unwrap();
    assert_eq!(
        (known.label, known.identity_id),
        (FaceLabel::Known, Some(rig.alice))
    );
    assert_eq!(*rig.matches.lock(), [rig.alice]);
    let mut names = Vec::new();
    for _ in 0..3 {
        names.push(match rig.events.next().await.unwrap().payload {
            EventPayload::FaceSeen(seen) => seen.identity_name,
            EventPayload::FaceMatchEvent(found) => Some(found.identity_name),
            other => panic!("{other:?}"),
        });
    }
    let unknown = Some("unknown".to_owned());
    assert_eq!(names, [None, unknown.clone(), unknown]);
}

/// adr/0074: somebody whose face was seen and who stays in view counts for
/// every review item opened meanwhile, though their face is not looked at
/// any more and even while another look is going on. Their sighting stays
/// one, and is not announced again.
#[tokio::test]
async fn a_face_still_in_view_is_linked_to_later_review_items() {
    let mut rig = Rig::new(false).await;
    for _ in 0..3 {
        rig.look(1, View::Face(ALICE)).await;
    }
    let first = rig.item;
    let known = rig.rows.lock().last().cloned().unwrap();
    assert_eq!(
        (known.label, known.review_item_id),
        (FaceLabel::Known, Some(first))
    );

    rig.item = ReviewItemId::new();
    let second = rig.item;
    for track in [1, 2, 1] {
        rig.look(track, View::Back).await;
    }
    rig.item = ReviewItemId::new();
    let third = rig.item;
    let busy = Arc::clone(&rig.watch.idle).acquire_owned().await.unwrap();
    rig.offer(1);
    drop(busy);
    rig.watch.finish().await;

    let rows = rig.rows.lock();
    let later: Vec<_> = rows.iter().skip(2).cloned().collect();
    let expected = [second, third].map(|item| FaceSightingRow {
        review_item_id: Some(item),
        ..known.clone()
    });
    assert_eq!(later, expected);
    let mut announced = 0;
    while let Some(Some(event)) = futures::FutureExt::now_or_never(rig.events.next()) {
        announced += usize::from(matches!(event.payload, EventPayload::FaceSeen(_)));
    }
    assert_eq!(announced, 2, "at first sight and when named");
}

/// One frame that looks like somebody else keeps a person unnamed for good.
#[tokio::test]
async fn frames_that_disagree_name_nobody() {
    let mut rig = Rig::new(true).await;
    for view in [ALICE, STRANGER, ALICE, ALICE, ALICE] {
        rig.look(1, View::Face(view)).await;
    }
    assert_eq!(rig.labels(), [FaceLabel::CantTell]);
    assert!(rig.matches.lock().is_empty());
    assert_eq!(rig.kept.lock().len(), 1, "somebody may tell who it is");
}

/// Issue 79: a stranger is kept once, and enrolling from what was kept
/// recognises them the next time they are seen. Removing the sample undoes
/// it as soon.
#[tokio::test]
async fn an_assigned_face_is_recognised_on_the_next_sighting() {
    let mut rig = Rig::new(true).await;
    for _ in 0..3 {
        rig.look(1, View::Face(STRANGER)).await;
    }
    assert_eq!(rig.labels(), [FaceLabel::CantTell, FaceLabel::Unknown]);
    rig.watch.lost(1);
    let (face, jpeg) = {
        let kept = rig.kept.lock();
        assert_eq!(kept.len(), 1);
        kept.first().cloned().unwrap()
    };
    assert_eq!(face.sighting_id, rig.rows.lock().first().unwrap().id);
    let crop = image::load_from_memory(&jpeg).unwrap();
    assert_eq!((crop.width(), crop.height()), (112, 112));

    let bob = FaceIdentityId::new();
    rig.enrolled.lock().push(enrollment(bob, &face.embedding));
    crate::face::FaceMatcher::refresh(&*rig.matcher)
        .await
        .unwrap();
    for _ in 0..3 {
        rig.look(2, View::Face(STRANGER)).await;
    }
    assert_eq!(*rig.matches.lock(), [bob]);

    rig.enrolled.lock().retain(|e| e.identity_id != bob);
    crate::face::FaceMatcher::refresh(&*rig.matcher)
        .await
        .unwrap();
    for _ in 0..3 {
        rig.look(3, View::Face(STRANGER)).await;
    }
    assert_eq!(rig.labels().last(), Some(&FaceLabel::Unknown));
    assert_eq!(rig.matches.lock().len(), 1);
}

/// Somebody who leaves before enough was seen cannot be told, and is kept
/// from their best usable view, whether the track or analysis ends.
#[tokio::test]
async fn somebody_who_leaves_early_is_kept() {
    let mut rig = Rig::new(true).await;
    for track in [1, 2] {
        rig.look(track, View::Face(BLURRED)).await;
        rig.look(track, View::Back).await;
    }
    assert!(rig.kept.lock().is_empty());
    rig.watch.lost(1);
    rig.watch.finish().await;
    assert_eq!(rig.kept.lock().len(), 2);
    assert!(
        rig.rows
            .lock()
            .iter()
            .all(|r| r.label == FaceLabel::CantTell)
    );
}

/// adr/0074: keeping faces is opt-in.
#[tokio::test]
async fn nothing_is_kept_without_a_memory() {
    let mut rig = Rig::new(false).await;
    for _ in 0..3 {
        rig.look(1, View::Face(STRANGER)).await;
    }
    rig.look(2, View::Face(BLURRED)).await;
    rig.watch.finish().await;
    assert_eq!(rig.rows.lock().len(), 3);
    assert!(rig.kept.lock().is_empty());
}

/// Somebody who never shows a face is looked at once a second, not at every
/// frame, and again at once when they do.
#[tokio::test]
async fn a_turned_back_is_looked_at_less_often() {
    let mut rig = Rig::new(false).await;
    for _ in 0..23 {
        rig.look(1, View::Back).await;
    }
    // At 100, 200, 300, 1300 and 2300 ms.
    assert_eq!(*rig.models.looks.lock(), 5);
    assert!(rig.rows.lock().is_empty());
    for _ in 0..12 {
        rig.look(1, View::Face(ALICE)).await;
    }
    assert_eq!(rig.labels().last(), Some(&FaceLabel::Known));
}

/// A panic in the face models costs what was known of the people in view,
/// and nothing after it.
#[tokio::test]
async fn a_panic_does_not_end_face_watching() {
    let mut rig = Rig::new(false).await;
    rig.look(1, View::Panic).await;
    // The task is gone once its queue is.
    if let Some((_, running)) = &rig.watch.running {
        running.queue.closed().await;
    }
    for _ in 0..3 {
        rig.look(1, View::Face(ALICE)).await;
    }
    assert_eq!(*rig.matches.lock(), [rig.alice]);
}

/// A sighting whose write fails is still announced, and is written once the
/// database is back.
#[tokio::test]
async fn a_failed_write_is_announced_and_retried() {
    let stored: Arc<Mutex<Vec<FaceSightingRow>>> = Arc::default();
    let mut sink = MockDetectionSink::new();
    sink.expect_record_face_sighting()
        .times(1)
        .returning(|_| Err(PortError::new(std::io::Error::other("database down"))));
    sink.expect_record_face_sighting().returning({
        let stored = Arc::clone(&stored);
        move |row| {
            stored.lock().push(row.clone());
            Ok(())
        }
    });
    let sink: Arc<dyn DetectionSink> = Arc::new(sink);
    let bus = Arc::new(BroadcastEventBus::new(4));
    let mut events = bus.subscribe();
    let deferred = Arc::new(DeferredWriteQueue::new(
        8,
        Duration::from_secs(300),
        WallClock::shared(),
        Arc::new(HealthSignal::new("cv:persistence", bus.clone())),
        "cv-writes",
    ));
    let outputs = AnalysisOutputs {
        sink: sink.clone(),
        reviews: Arc::new(MockReviewSink::new()),
        gallery: Arc::new(MockFaceGallery::new()),
        event_bus: bus,
        clock: WallClock::shared(),
        cursors: None,
        deferred: Some(deferred.clone()),
        stills: None,
    };
    let row = FaceSightingRow {
        id: FaceSightingId::new(),
        camera_id: CameraId::new(),
        recording_id: None,
        segment_id: None,
        review_item_id: None,
        occurred_at: Timestamp::now(),
        label: FaceLabel::CantTell,
        identity_id: None,
        confidence: 0.6,
        bbox: [0.0; 4],
    };
    face_seen(&outputs, &row, None).await;
    let event = events.next().await.unwrap();
    assert!(matches!(event.payload, EventPayload::FaceSeen(seen) if seen.sighting == row));

    assert!(stored.lock().is_empty());
    assert_eq!(deferred.depth(), 1);
    deferred.flush(&sink).await;
    assert_eq!(*stored.lock(), [row]);
    assert_eq!(deferred.depth(), 0);
}
