#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::CameraId;
use proptest::prelude::*;
use tokio::sync::mpsc;

use super::*;
use crate::ingest::SyntheticCameraIngest;

#[test]
fn keyframes_carry_the_parameter_sets_first() {
    let params = StreamParameters {
        sps: vec![Bytes::from_static(&[0, 0, 0, 1, 0x67, 1])],
        pps: vec![Bytes::from_static(&[0, 0, 0, 1, 0x68, 2])],
        ..StreamParameters::default()
    };
    let payload = Bytes::from_static(&[0, 0, 0, 1, 0x65, 3]);
    let out = with_parameter_sets(&params, &payload);
    assert_eq!(
        &out[..],
        &[
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3
        ]
    );
    assert_eq!(
        with_parameter_sets(&StreamParameters::default(), &payload),
        payload
    );
}

proptest! {
    /// The delay never exceeds the cap, never falls below half the first
    /// step, and never shrinks as failures mount (before jitter).
    #[test]
    fn backoff_is_bounded_and_monotonic(failures in 1u32..64, jitter in 0.0f64..=1.0) {
        let b = SubstreamBackoff::default();
        let d = b.delay(failures, jitter);
        prop_assert!(d <= b.max);
        prop_assert!(d >= b.initial / 2);
        prop_assert!(b.delay(failures, 0.0) <= b.delay(failures + 1, 0.0));
    }
}

/// A session that ends is reconnected, and every keyframe from either
/// session leads with the parameter sets.
#[tokio::test]
async fn an_ended_session_is_reconnected() {
    let ingest = Arc::new(
        SyntheticCameraIngest::new(CameraId::new())
            .with_keyframe_every(2)
            .with_frame_interval(Duration::from_millis(1))
            .with_total_frames(3),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run_substream(
        ingest,
        SubstreamBackoff {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(2),
        },
        cancel.clone(),
        move |frame| {
            let _ = tx.send(frame);
        },
    ));
    let mut frames = Vec::new();
    while frames.len() < 6 {
        frames.push(rx.recv().await.unwrap());
    }
    cancel.cancel();
    task.await.unwrap();
    // Sequence numbers restart: the second session's first frame is 0.
    let keyframes: Vec<_> = frames.iter().filter(|f| f.is_keyframe).collect();
    assert!(keyframes.len() >= 3);
    for k in keyframes {
        assert_eq!(&k.payload[..5], &[0, 0, 0, 1, 0x67]);
    }
    assert!(!frames[1].payload.starts_with(&[0, 0, 0, 1, 0x67]));
}
