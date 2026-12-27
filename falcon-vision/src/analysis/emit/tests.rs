use falcon_core::{
    BroadcastEventBus, CameraId, DetectionEvent, MockDetectionSink, PortError, WallClock,
};
use falcon_db::{DetectionFilter, Pool, Repositories};
use futures::FutureExt as _;
use tokio_stream::StreamExt as _;

use super::*;

const DEBOUNCE: Duration = Duration::from_secs(3600);

/// Outputs over a fresh database, which is returned to read rows back from.
async fn outputs(cursors: Option<RecordingCursors>) -> (AnalysisOutputs, Arc<Repositories>) {
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Arc::new(Repositories::from_pool(pool));
    let outputs = AnalysisOutputs {
        sink: repos.clone(),
        reviews: repos.clone(),
        gallery: repos.clone(),
        event_bus: Arc::new(BroadcastEventBus::new(16)),
        clock: WallClock::shared(),
        cursors,
        deferred: None,
        stills: None,
    };
    (outputs, repos)
}

fn track(label: &str) -> Track {
    Track {
        id: 1,
        label: label.into(),
        bbox: BoundingBox {
            xmin: 1.0,
            ymin: 2.0,
            xmax: 3.0,
            ymax: 4.0,
        },
        confidence: 0.9,
        hits: 3,
        misses: 0,
        confirmed: true,
        first_seen: Duration::ZERO,
        last_seen: Duration::ZERO,
    }
}

async fn rows(repos: &Repositories) -> Vec<DetectionEventRow> {
    repos
        .detections
        .list(&DetectionFilter::default(), 10, 0)
        .await
        .unwrap()
}

/// Report one person on `camera` and return the row and the event it made.
async fn report(
    camera: CameraId,
    cursors: Option<RecordingCursors>,
) -> (DetectionEventRow, EventId, DetectionEvent) {
    let (outputs, repos) = outputs(cursors).await;
    let mut events = outputs.event_bus.subscribe();
    let reported = Emitter::new(camera, DEBOUNCE)
        .track_confirmed(&outputs, &track("person"), None)
        .await
        .unwrap();
    assert!(reported);
    let event = events.next().now_or_never().flatten().unwrap();
    let EventPayload::DetectionEvent(detection) = event.payload else {
        panic!("not a detection: {:?}", event.payload);
    };
    let [row] = rows(&repos).await.try_into().unwrap();
    (row, event.id, detection)
}

/// A detection leads to its video, and a subscriber and a later query find
/// the same video under the same id.
#[tokio::test]
async fn a_detection_names_the_footage_being_recorded() {
    let (camera, recording, segment) = (CameraId::new(), RecordingId::new(), SegmentId::new());
    let cursors = RecordingCursors::new();
    cursors.open(camera, recording, segment);

    let (row, event_id, event) = report(camera, Some(cursors)).await;

    assert_eq!(event_id, row.id);
    let footage = (Some(recording), Some(segment));
    assert_eq!((row.recording_id, row.segment_id), footage);
    assert_eq!((event.recording_id, event.segment_id), footage);
}

/// A camera that is not recording is still reported, unlinked: never linked
/// to another camera's footage.
#[tokio::test]
async fn a_detection_without_footage_is_reported_unlinked() {
    let others = RecordingCursors::new();
    others.open(CameraId::new(), RecordingId::new(), SegmentId::new());
    for cursors in [None, Some(others)] {
        let (row, _, event) = report(CameraId::new(), cursors).await;
        assert_eq!((row.recording_id, row.segment_id), (None, None));
        assert_eq!((event.recording_id, event.segment_id), (None, None));
    }
}

/// Within the debounce a label is reported once, and another label is not
/// held back by it.
#[tokio::test]
async fn the_debounce_is_per_label() {
    let (outputs, repos) = outputs(None).await;
    let mut emitter = Emitter::new(CameraId::new(), DEBOUNCE);
    let mut reported = Vec::new();
    for label in ["person", "person", "car", "person"] {
        let track = track(label);
        reported.push(
            emitter
                .track_confirmed(&outputs, &track, None)
                .await
                .unwrap(),
        );
    }
    assert_eq!(reported, [true, false, true, false]);
    assert_eq!(rows(&repos).await.len(), 2);
}

/// A failed insert with no retry queue reported nothing, so it must not hold
/// back the next detection for the whole debounce.
#[tokio::test]
async fn a_failed_insert_does_not_start_the_debounce() {
    let (mut outputs, _repos) = outputs(None).await;
    let mut sink = MockDetectionSink::new();
    let mut outage = mockall::Sequence::new();
    sink.expect_insert_detection()
        .once()
        .in_sequence(&mut outage)
        .returning(|_| Err(PortError::from_boxed("synthetic outage".into())));
    sink.expect_insert_detection()
        .once()
        .in_sequence(&mut outage)
        .returning(|_| Ok(()));
    outputs.sink = Arc::new(sink);
    let mut events = outputs.event_bus.subscribe();
    let mut emitter = Emitter::new(CameraId::new(), DEBOUNCE);
    let person = track("person");

    let failed = emitter.track_confirmed(&outputs, &person, None).await;
    assert!(matches!(failed, Err(CvError::Persistence(_))), "{failed:?}");
    assert!(
        events.next().now_or_never().is_none(),
        "published a lost row"
    );
    assert!(
        emitter
            .track_confirmed(&outputs, &person, None)
            .await
            .unwrap()
    );
}
