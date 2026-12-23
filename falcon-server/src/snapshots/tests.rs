#![allow(clippy::unwrap_used)]

use falcon_media::StreamParameters;
use jiff::Timestamp;
use testkit::TestClock;

use super::*;

/// A real 64x64 H.264 keyframe, parameter sets in-band.
const KEYFRAME: &[u8] = include_bytes!("../../../falcon-vision/tests/fixtures/keyframe_64x64.h264");

fn keyframe(camera_id: CameraId, received_at: Timestamp) -> KeyframeNotice {
    KeyframeNotice {
        camera_id,
        codec: VideoCodec::H264,
        payload: Bytes::from_static(KEYFRAME),
        pts: Duration::ZERO,
        received_at,
        params: Arc::new(StreamParameters::default()),
    }
}

fn everywhere() -> MaskConfig {
    MaskConfig {
        name: "all".into(),
        polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
    }
}

fn pixels(snapshot: &Snapshot) -> image::RgbImage {
    image::load_from_memory(&snapshot.jpeg).unwrap().to_rgb8()
}

fn is_black(image: &image::RgbImage) -> bool {
    image.pixels().all(|p| p.0.iter().all(|c| *c < 20))
}

fn over(clock: &Arc<TestClock>) -> Snapshots {
    Snapshots::new(clock.clone())
}

/// Acceptance of #36: an H.264 main stream's keyframe comes back at full
/// size, with the camera's masks applied.
#[tokio::test]
async fn an_h264_keyframe_becomes_a_masked_snapshot() {
    let clock = Arc::new(TestClock::new());
    let snapshots = over(&clock);
    let (open, masked) = (CameraId::new(), CameraId::new());
    let at = clock.now();
    snapshots.tap(open, Vec::new()).hold(keyframe(open, at));
    snapshots
        .tap(masked, vec![everywhere()])
        .hold(keyframe(masked, at));

    let shown = snapshots.snapshot(open).await.unwrap();
    assert_eq!(shown.captured_at, at);
    assert_eq!(pixels(&shown).dimensions(), (64, 64));
    assert!(!is_black(&pixels(&shown)));
    assert!(is_black(&pixels(
        &snapshots.snapshot(masked).await.unwrap()
    )));
}

/// Acceptance of #36: H.265 is refused, saying why.
#[tokio::test]
async fn an_h265_keyframe_is_refused_by_name() {
    let clock = Arc::new(TestClock::new());
    let snapshots = over(&clock);
    let camera = CameraId::new();
    snapshots.tap(camera, Vec::new()).hold(KeyframeNotice {
        codec: VideoCodec::H265,
        ..keyframe(camera, clock.now())
    });
    let refused = snapshots.snapshot(camera).await.unwrap_err();
    assert_eq!(refused, SnapshotError::UnsupportedCodec("H.265"));
    assert!(refused.to_string().contains("H.264"));
}

#[tokio::test]
async fn only_a_recent_keyframe_of_a_running_camera_is_shown() {
    let clock = Arc::new(TestClock::new());
    let snapshots = over(&clock);
    let camera = CameraId::new();
    let refused = |r: Result<Snapshot, SnapshotError>| r.unwrap_err() == SnapshotError::NoKeyframe;

    assert!(refused(snapshots.snapshot(camera).await), "not running");
    let tap = snapshots.tap(camera, Vec::new());
    assert!(refused(snapshots.snapshot(camera).await), "none sent yet");
    tap.hold(keyframe(camera, clock.now()));
    assert!(snapshots.snapshot(camera).await.is_ok());
    clock.advance(Duration::from_secs(61));
    assert!(refused(snapshots.snapshot(camera).await), "stream stopped");
    tap.hold(keyframe(camera, clock.now()));
    assert!(snapshots.snapshot(camera).await.is_ok());
    snapshots.remove(camera);
    assert!(refused(snapshots.snapshot(camera).await), "stopped");
}

#[tokio::test]
async fn an_undecodable_keyframe_is_reported() {
    let clock = Arc::new(TestClock::new());
    let snapshots = over(&clock);
    let camera = CameraId::new();
    snapshots.tap(camera, Vec::new()).hold(KeyframeNotice {
        payload: Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3]),
        ..keyframe(camera, clock.now())
    });
    assert_eq!(
        snapshots.snapshot(camera).await.unwrap_err(),
        SnapshotError::Undecodable
    );
}

/// A keyframe is decoded once however often it is asked for, and its
/// picture is not shown for the next one.
#[tokio::test]
async fn a_keyframe_is_decoded_once() {
    let clock = Arc::new(TestClock::new());
    let snapshots = over(&clock);
    let camera = CameraId::new();
    let tap = snapshots.tap(camera, Vec::new());
    tap.hold(keyframe(camera, clock.now()));
    let first = snapshots.snapshot(camera).await.unwrap();
    let again = snapshots.snapshot(camera).await.unwrap();
    assert_eq!(
        first.jpeg.as_ptr(),
        again.jpeg.as_ptr(),
        "the same bytes, not a second decode's"
    );

    clock.advance(Duration::from_secs(1));
    tap.hold(keyframe(camera, clock.now()));
    let next = snapshots.snapshot(camera).await.unwrap();
    assert_eq!(next.captured_at, clock.now());
    assert_ne!(first.jpeg.as_ptr(), next.jpeg.as_ptr());
}

#[tokio::test(start_paused = true)]
async fn a_request_gives_up_waiting_for_its_turn() {
    let clock = Arc::new(TestClock::new());
    let snapshots = over(&clock);
    let camera = CameraId::new();
    snapshots
        .tap(camera, Vec::new())
        .hold(keyframe(camera, clock.now()));
    let _turn = snapshots.decoding.clone().acquire_owned().await.unwrap();
    assert_eq!(
        snapshots.snapshot(camera).await.unwrap_err(),
        SnapshotError::Busy
    );
}
