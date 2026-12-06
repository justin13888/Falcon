#![allow(clippy::unwrap_used)]

use proptest::prelude::*;

use super::*;

const HOLD: Duration = Duration::from_secs(5);
const MAX: Duration = Duration::from_secs(60);

fn device(max_alarm: Option<Duration>) -> DeviceMotion {
    DeviceMotion::new(
        CameraId::new(),
        DeviceMotionConfig {
            hold: HOLD,
            max_alarm,
        },
    )
}

fn secs(t0: Instant, s: u64) -> Instant {
    t0 + Duration::from_secs(s)
}

#[test]
fn no_notification_is_no_information() {
    let d = device(Some(MAX));
    let t0 = Instant::now();
    assert_eq!(d.verdict_at(t0), DeviceVerdict::Unknown);
    // A subscription answering is not a verdict.
    d.feed_restored();
    assert_eq!(d.verdict_at(t0), DeviceVerdict::Unknown);
}

#[test]
fn motion_holds_after_it_ends() {
    let d = device(Some(MAX));
    let t0 = Instant::now();
    d.record_at(true, t0);
    assert_eq!(d.verdict_at(secs(t0, 1)), DeviceVerdict::Motion);
    d.record_at(false, secs(t0, 10));
    assert_eq!(d.verdict_at(secs(t0, 14)), DeviceVerdict::Motion);
    assert_eq!(d.verdict_at(secs(t0, 15)), DeviceVerdict::Still);
}

/// A device that never sends motion-off stops triggering analysis at the
/// maximum, and resending motion-on does not re-arm it.
#[test]
fn a_stuck_alarm_expires_at_the_maximum() {
    let d = device(Some(MAX));
    let t0 = Instant::now();
    d.record_at(true, t0);
    assert_eq!(d.verdict_at(secs(t0, 59)), DeviceVerdict::Motion);
    assert_eq!(d.verdict_at(secs(t0, 60)), DeviceVerdict::Still);
    d.record_at(true, secs(t0, 61));
    assert_eq!(d.verdict_at(secs(t0, 62)), DeviceVerdict::Still);
    // Its eventual motion-off starts no hold: the alarm was already over.
    d.record_at(false, secs(t0, 70));
    assert_eq!(d.verdict_at(secs(t0, 71)), DeviceVerdict::Still);
    // A fresh edge is a new alarm with a full maximum.
    d.record_at(true, secs(t0, 80));
    assert_eq!(d.verdict_at(secs(t0, 139)), DeviceVerdict::Motion);
    assert_eq!(d.verdict_at(secs(t0, 140)), DeviceVerdict::Still);
}

#[test]
fn no_maximum_never_expires() {
    let d = device(None);
    let t0 = Instant::now();
    d.record_at(true, t0);
    assert_eq!(d.verdict_at(secs(t0, 86_400)), DeviceVerdict::Motion);
}

/// A lost feed is no information; once it returns the last state stands.
#[test]
fn a_lost_feed_is_unknown_until_restored() {
    let d = device(Some(MAX));
    let t0 = Instant::now();
    d.record_at(false, t0);
    assert_eq!(d.verdict_at(t0), DeviceVerdict::Still);
    d.feed_lost();
    assert_eq!(d.verdict_at(t0), DeviceVerdict::Unknown);
    d.feed_restored();
    assert_eq!(d.verdict_at(t0), DeviceVerdict::Still);
}

#[test]
fn the_plan_table() {
    use DeviceVerdict::{Motion, Still, Unknown};
    use MotionSource::{Both, Luma, Onvif};
    let luma = UnitPlan {
        decode: true,
        luma: true,
        tiles: false,
    };
    for verdict in [Unknown, Motion, Still] {
        assert_eq!(plan(Luma, verdict), luma, "luma ignores the device");
    }
    assert_eq!(
        plan(Onvif, Unknown),
        luma,
        "no information analyses as luma"
    );
    assert_eq!(plan(Both, Unknown), luma);
    assert_eq!(
        plan(Onvif, Still),
        UnitPlan {
            decode: false,
            luma: false,
            tiles: false
        },
        "onvif mode decodes nothing while the device is still"
    );
    assert_eq!(
        plan(Onvif, Motion),
        UnitPlan {
            decode: true,
            luma: false,
            tiles: true
        }
    );
    assert_eq!(plan(Both, Still), luma);
    assert_eq!(
        plan(Both, Motion),
        UnitPlan {
            decode: true,
            luma: true,
            tiles: true
        }
    );
}

#[test]
fn a_device_mode_without_a_device_is_luma() {
    assert!(matches!(
        AnalysisMotion::new(MotionSource::Onvif, None),
        AnalysisMotion::Luma
    ));
    let d = Arc::new(device(None));
    assert!(matches!(
        AnalysisMotion::new(MotionSource::Both, Some(d.clone())),
        AnalysisMotion::Both(_)
    ));
    assert!(matches!(
        AnalysisMotion::new(MotionSource::Luma, Some(d)),
        AnalysisMotion::Luma
    ));
}

proptest! {
    /// Whatever the plans and frame types, the decoder never sees a
    /// non-keyframe straight after a skipped unit, and an admitted
    /// keyframe always reaches it.
    #[test]
    fn resync_never_feeds_a_broken_chain(
        steps in prop::collection::vec((any::<bool>(), any::<bool>()), 0..64),
    ) {
        let decode = UnitPlan { decode: true, luma: false, tiles: true };
        let skip = UnitPlan { decode: false, luma: false, tiles: false };
        let mut resync = Resync::default();
        // Whether the decoder's reference chain is intact.
        let mut intact = true;
        for (decodes, keyframe) in steps {
            let admitted = resync.admit(if decodes { decode } else { skip }, keyframe);
            if !decodes {
                prop_assert!(!admitted);
                intact = false;
                continue;
            }
            if keyframe {
                prop_assert!(admitted);
                intact = true;
            }
            if admitted {
                prop_assert!(intact, "a P-frame reached a decoder missing its references");
            }
        }
    }
}
