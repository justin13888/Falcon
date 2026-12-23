#![allow(clippy::unwrap_used)]

use std::time::Duration;

use bytes::Bytes;
use image::{DynamicImage, GrayImage};
use jiff::Timestamp;

use super::*;
use falcon_media::{AlwaysRecord, FrameKind, VideoCodec};

fn frame(size: usize) -> MediaFrame {
    MediaFrame {
        payload: Bytes::from(vec![0u8; size]),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: Duration::ZERO,
        dts: Duration::ZERO,
        is_keyframe: false,
        received_at: Timestamp::now(),
    }
}

#[tokio::test]
async fn always_record_returns_record() {
    let g = AlwaysRecord;
    assert_eq!(g.decide(&frame(10)).await.unwrap(), MotionDecision::Record);
}

#[tokio::test]
async fn payload_delta_skips_steady_state() {
    let g = PayloadDeltaGate::new(50);
    // first frame seeds; second is the same size -> skip
    assert_eq!(g.decide(&frame(100)).await.unwrap(), MotionDecision::Record); // first vs 0 -> 100 delta
    assert_eq!(g.decide(&frame(100)).await.unwrap(), MotionDecision::Skip);
    assert_eq!(g.decide(&frame(200)).await.unwrap(), MotionDecision::Record); // 100 delta
}

// ---------------------------------------------------------------------------
// LumaDeltaGate ([stream/recording] `LumaDeltaGate` design; S64 Verify line)
// ---------------------------------------------------------------------------

/// A keyframe at `pts` seconds (payload content is irrelevant to the gate).
fn keyframe_at(pts_secs: f64) -> MediaFrame {
    MediaFrame {
        payload: Bytes::from_static(b"kf"),
        kind: FrameKind::Video(VideoCodec::H264),
        pts: Duration::from_secs_f64(pts_secs),
        dts: Duration::from_secs_f64(pts_secs),
        is_keyframe: true,
        received_at: Timestamp::now(),
    }
}

fn inter_frame_at(pts_secs: f64) -> MediaFrame {
    MediaFrame {
        is_keyframe: false,
        ..keyframe_at(pts_secs)
    }
}

/// A flat 320x180 (exact analysis resolution, 16:9) luma image.
fn flat(luma: u8) -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_pixel(320, 180, image::Luma([luma])))
}

/// A flat image with a `w` x `h` block of `block_luma` at (40, 40): localized,
/// structure-destroying change — a stand-in for a subject entering the frame.
fn with_block(base_luma: u8, block_luma: u8, w: u32, h: u32) -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_fn(320, 180, |x, y| {
        if (40..40 + w).contains(&x) && (40..40 + h).contains(&y) {
            image::Luma([block_luma])
        } else {
            image::Luma([base_luma])
        }
    }))
}

/// A horizontally textured image (structure survives illumination shifts).
fn textured(offset: u8) -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_fn(320, 180, |x, _y| {
        image::Luma([((x % 32) * 4) as u8 + offset])
    }))
}

fn gate() -> LumaDeltaGate {
    LumaDeltaGate::new(falcon_core::CameraId::new(), LumaDeltaConfig::default())
}

/// Feed a keyframe's analysis and decide it, in the observe-then-decide
/// order the wiring produces when the CV feed keeps up.
async fn observe_and_decide(
    g: &LumaDeltaGate,
    pts_secs: f64,
    image: &DynamicImage,
) -> MotionDecision {
    let f = keyframe_at(pts_secs);
    g.observe_keyframe(f.pts, image);
    g.decide(&f).await.unwrap()
}

/// Documented thresholds: a block covering ~5.5% of the frame with a luma
/// delta of 100 fires the 2% sensitivity, survives SSIM refinement, and arms
/// the gate; the flat baseline before it does not.
#[tokio::test]
async fn structural_change_at_documented_thresholds_triggers() {
    let g = gate();
    // First keyframe seeds the baseline: no verdict change, still Idle.
    assert_eq!(
        observe_and_decide(&g, 0.0, &flat(100)).await,
        MotionDecision::Skip
    );
    // Identical scene: still Idle.
    assert_eq!(
        observe_and_decide(&g, 2.0, &flat(100)).await,
        MotionDecision::Skip
    );
    // 80x40 block = 3 200 px of 57 600 = 5.6% >= 2%, delta 100 >= 12,
    // flat->flat block windows score SSIM ~0.80 < 0.90: confirmed.
    assert_eq!(
        observe_and_decide(&g, 4.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
}

/// A per-pixel delta below `motion_luma_threshold` (12) is sensor noise and
/// never counts, however many pixels it covers.
#[tokio::test]
async fn sub_threshold_luma_delta_is_ignored() {
    let g = gate();
    assert_eq!(
        observe_and_decide(&g, 0.0, &flat(100)).await,
        MotionDecision::Skip
    );
    assert_eq!(
        observe_and_decide(&g, 2.0, &flat(108)).await,
        MotionDecision::Skip
    );
}

/// A change covering less than `motion_sensitivity` (2%) of the frame does
/// not arm the gate from Idle.
#[tokio::test]
async fn sub_sensitivity_area_does_not_trigger() {
    let g = gate();
    assert_eq!(
        observe_and_decide(&g, 0.0, &flat(100)).await,
        MotionDecision::Skip
    );
    // 36x24 block = 864 px = 1.5% < 2%.
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block(100, 200, 36, 24)).await,
        MotionDecision::Skip
    );
}

/// A global illumination step (every pixel shifts, structure preserved)
/// passes the luma-delta candidate test but is rejected by SSIM refinement —
/// the false positive class the refinement exists for.
#[tokio::test]
async fn global_illumination_step_is_rejected_by_ssim() {
    let g = gate();
    assert_eq!(
        observe_and_decide(&g, 0.0, &textured(64)).await,
        MotionDecision::Skip
    );
    // +40 everywhere: 100% of pixels changed (>= 2%), but local structure is
    // intact, so mean SSIM stays >= 0.90 and the candidate is rejected.
    assert_eq!(
        observe_and_decide(&g, 2.0, &textured(104)).await,
        MotionDecision::Skip
    );
}

/// Cooldown: the gate releases only after `motion_cooldown_seconds` (10s) of
/// media time with no confirmed trigger, and a subject who pauses briefly
/// does not flap recording off and on (hysteresis).
#[tokio::test]
async fn cooldown_releases_after_media_time_and_prevents_flapping() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    // Arm at t=2.
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
    // Static scene again; 4s < 10s cooldown: still recording (no flap).
    assert_eq!(
        observe_and_decide(&g, 4.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
    assert_eq!(
        observe_and_decide(&g, 6.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
    // Motion resumes at t=8: cooldown restarts from 8.
    assert_eq!(
        observe_and_decide(&g, 8.0, &flat(100)).await,
        MotionDecision::Record
    );
    // t=17.9 is 9.9s after the t=8 trigger: still armed.
    assert_eq!(
        observe_and_decide(&g, 17.9, &flat(100)).await,
        MotionDecision::Record
    );
    // t=18.1 is >= 10s after the last confirmed trigger: released.
    assert_eq!(
        observe_and_decide(&g, 18.1, &flat(100)).await,
        MotionDecision::Skip
    );
}

/// Wait — the t=8 observe above sees flat(100) against a block baseline,
/// which *is* a confirmed structural change (the subject leaving). That is
/// deliberate: motion is symmetric. This test pins the asymmetric hysteresis
/// instead: while Active the sensitivity halves, so sustained weak motion
/// (1.5%: below the 2% arming bar, above the 1% holding bar) keeps the gate
/// armed but can never arm it from Idle.
#[tokio::test]
async fn weak_motion_holds_the_gate_but_cannot_arm_it() {
    let weak_a = with_block(100, 200, 36, 24); // 1.5% of the frame
    let weak_b = flat(100);

    // From Idle: alternating weak frames never arm.
    let g = gate();
    observe_and_decide(&g, 0.0, &weak_b).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &weak_a).await,
        MotionDecision::Skip
    );
    assert_eq!(
        observe_and_decide(&g, 4.0, &weak_b).await,
        MotionDecision::Skip
    );

    // From Active: the same weak alternation keeps refreshing the cooldown
    // far past the 10s window.
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
    let mut pts = 4.0;
    for i in 0..10 {
        let img = if i % 2 == 0 { &weak_b } else { &weak_a };
        assert_eq!(
            observe_and_decide(&g, pts, img).await,
            MotionDecision::Record,
            "weak motion at t={pts} must hold the gate open"
        );
        pts += 2.0;
    }
}

/// adr/0053: decide() never waits for analysis. A keyframe decided before
/// its analysis gets the held verdict, and the trigger analysis confirms for
/// it afterwards is reported once as late motion from that keyframe.
#[tokio::test]
async fn a_trigger_confirmed_after_its_keyframe_was_decided_is_late_motion() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(g.take_late_motion(), None);
    // Analysis stalls: keyframes 2 and 4 and the frames between them are
    // answered at once with the held Idle verdict.
    for frame in [keyframe_at(2.0), inter_frame_at(3.0), keyframe_at(4.0)] {
        assert_eq!(g.decide(&frame).await.unwrap(), MotionDecision::Skip);
    }
    // Analysis catches up: the subject was there from keyframe 2.
    g.observe_keyframe(Duration::from_secs(2), &with_block(100, 200, 80, 40));
    g.observe_keyframe(Duration::from_secs(4), &with_block(100, 200, 80, 40));
    assert_eq!(g.take_late_motion(), Some(Duration::from_secs(2)));
    assert_eq!(g.take_late_motion(), None, "taking it clears it");
    // The gate is armed now, so what follows records on time.
    assert_eq!(
        g.decide(&inter_frame_at(4.5)).await.unwrap(),
        MotionDecision::Record
    );
}

/// A trigger analysed before its keyframe is decided is on time, not late,
/// and so is one landing while the gate already answers Record.
#[tokio::test]
async fn a_trigger_the_recorder_has_not_reached_is_not_late() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    // Analysis ahead of the recorder.
    g.observe_keyframe(Duration::from_secs(2), &with_block(100, 200, 80, 40));
    assert_eq!(
        g.decide(&keyframe_at(2.0)).await.unwrap(),
        MotionDecision::Record
    );
    // Armed: a later trigger the recorder already passed was recorded.
    assert_eq!(
        g.decide(&keyframe_at(4.0)).await.unwrap(),
        MotionDecision::Record
    );
    g.observe_keyframe(Duration::from_secs(4), &flat(100));
    assert_eq!(g.take_late_motion(), None);
}

/// Late motion starts where the Skip answers began when the trigger is
/// older than them: the frames before were answered Record already.
#[tokio::test]
async fn late_motion_starts_no_earlier_than_the_skips() {
    let block = with_block(100, 200, 80, 40);
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    g.observe_keyframe(Duration::from_secs(2), &block);
    // Armed: the recorder runs ahead of analysis through 16 s.
    for pts in (1..=8).map(|k| f64::from(k) * 2.0) {
        assert_eq!(
            g.decide(&keyframe_at(pts)).await.unwrap(),
            MotionDecision::Record
        );
    }
    // Analysis of 4-14 s: the subject leaves at 4 s and the gate releases
    // a cooldown later, at 14 s.
    for k in 2..=7 {
        g.observe_keyframe(Duration::from_secs(k * 2), &flat(100));
    }
    assert_eq!(g.take_late_motion(), None, "every frame so far was Record");
    assert_eq!(
        g.decide(&keyframe_at(18.0)).await.unwrap(),
        MotionDecision::Skip
    );
    // The subject is back at 16 s, which was answered Record; 18 s was not.
    g.observe_keyframe(Duration::from_secs(16), &block);
    assert_eq!(g.take_late_motion(), Some(Duration::from_secs(18)));
}

/// A fresh media timeline (a reconnect) forgets late motion found on the
/// old one: its PTS mean nothing on the new one.
#[tokio::test]
async fn a_new_timeline_forgets_late_motion() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    g.decide(&keyframe_at(2.0)).await.unwrap();
    g.observe_keyframe(Duration::from_secs(2), &with_block(100, 200, 80, 40));
    g.decide(&keyframe_at(0.5)).await.unwrap();
    assert_eq!(g.take_late_motion(), None);
}

/// When no analysis arrives (CV feed stalled or the keyframe was dropped
/// from the ring), decide() holds the last verdict without waiting.
#[tokio::test]
async fn decide_holds_the_last_verdict_without_analysis() {
    let g = gate();
    // Arm the gate first so "last verdict" is observable as Record.
    observe_and_decide(&g, 0.0, &flat(100)).await;
    observe_and_decide(&g, 2.0, &with_block(100, 200, 80, 40)).await;
    // No analysis for t=4 ever arrives; the armed verdict holds at once.
    let verdict = g.decide(&keyframe_at(4.0)).await.unwrap();
    assert_eq!(verdict, MotionDecision::Record);
}

/// Between keyframes the gate holds its last verdict for every inter-frame,
/// in both states.
#[tokio::test]
async fn inter_frames_hold_the_last_verdict() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        g.decide(&inter_frame_at(0.5)).await.unwrap(),
        MotionDecision::Skip
    );
    observe_and_decide(&g, 2.0, &with_block(100, 200, 80, 40)).await;
    assert_eq!(
        g.decide(&inter_frame_at(2.5)).await.unwrap(),
        MotionDecision::Record
    );
}

/// A PTS regression (reconnect / fresh media timeline) re-seeds the baseline
/// and restarts the cooldown on the new timeline instead of wedging the
/// state machine against stale timestamps.
#[tokio::test]
async fn pts_regression_resets_the_timeline() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 100.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
    // Timeline restarts near zero (reconnect). The first keyframe re-seeds
    // the baseline (no diff across timelines) and the gate stays armed...
    assert_eq!(
        observe_and_decide(&g, 0.5, &flat(100)).await,
        MotionDecision::Record
    );
    // ...until cooldown elapses on the NEW timeline (0.5 + 10 = 10.5).
    assert_eq!(
        observe_and_decide(&g, 2.5, &flat(100)).await,
        MotionDecision::Record
    );
    assert_eq!(
        observe_and_decide(&g, 11.0, &flat(100)).await,
        MotionDecision::Skip
    );
}

/// Non-16:9 sources are letterbox-fit: only in-frame pixels count, so a
/// full-frame change on a square source still reads as 100% of the analysis
/// area and triggers.
#[tokio::test]
async fn non_16_9_source_counts_only_in_frame_pixels() {
    let g = gate();
    let square_a = DynamicImage::ImageLuma8(GrayImage::from_pixel(200, 200, image::Luma([100])));
    let square_b = DynamicImage::ImageLuma8(GrayImage::from_fn(200, 200, |x, y| {
        // Structural change: checkerboard replaces flat.
        image::Luma([if (x / 8 + y / 8) % 2 == 0 { 30 } else { 220 }])
    }));
    assert_eq!(
        observe_and_decide(&g, 0.0, &square_a).await,
        MotionDecision::Skip
    );
    assert_eq!(
        observe_and_decide(&g, 2.0, &square_b).await,
        MotionDecision::Record
    );
}

/// A resolution change (parameter rollover) re-seeds the baseline rather
/// than diffing buffers of different shapes.
#[tokio::test]
async fn resolution_change_reseeds_baseline() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    let small = DynamicImage::ImageLuma8(GrayImage::from_pixel(160, 90, image::Luma([220])));
    // Different analysis dimensions: no diff, no trigger, fresh baseline.
    assert_eq!(
        observe_and_decide(&g, 2.0, &small).await,
        MotionDecision::Skip
    );
}

// ---------------------------------------------------------------------------
// Motion zones ([stream/recording] "Per-camera polygon zones"; S65 Verify)
// ---------------------------------------------------------------------------

/// Rectangle helper in normalized coordinates.
fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<[f64; 2]> {
    vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
}

fn zoned_gate(zones: Vec<MotionZone>) -> LumaDeltaGate {
    LumaDeltaGate::new(
        falcon_core::CameraId::new(),
        LumaDeltaConfig {
            zones,
            ..LumaDeltaConfig::default()
        },
    )
}

/// A flat image with a `w` x `h` block of `block_luma` at `(x0, y0)`.
fn with_block_at(base_luma: u8, block_luma: u8, x0: u32, y0: u32, w: u32, h: u32) -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_fn(320, 180, |x, y| {
        if (x0..x0 + w).contains(&x) && (y0..y0 + h).contains(&y) {
            image::Luma([block_luma])
        } else {
            image::Luma([base_luma])
        }
    }))
}

/// The point of zones: motion inside a zone triggers; the *identical* motion
/// outside every zone is ignored entirely — not down-weighted, ignored
/// (pixels outside every zone enter no count and no denominator).
#[tokio::test]
async fn motion_inside_a_zone_triggers_and_outside_does_not() {
    // Left half of the frame at the default 2% sensitivity.
    let zones = || {
        vec![MotionZone {
            name: "left".to_string(),
            sensitivity: 0.02,
            polygon: rect(0.0, 0.0, 0.5, 1.0),
        }]
    };
    // 80x40 block at (40, 40): inside the left-half zone (x 40..120 < 160).
    // 3 200 px of the zone's 28 800 = 11% >= 2%, and flat->block windows
    // score SSIM well below the 0.90 confirm bound.
    let g = zoned_gate(zones());
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block_at(100, 200, 40, 40, 80, 40)).await,
        MotionDecision::Record
    );

    // The identical block at (200, 40): x 200..280 lies entirely outside the
    // zone — with S64's whole-frame gate this triggered (5.6% of the frame);
    // with the zone it must not.
    let g = zoned_gate(zones());
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block_at(100, 200, 200, 40, 80, 40)).await,
        MotionDecision::Skip
    );
}

/// Per-zone sensitivities apply independently: the same-size change fires
/// the sensitive zone and not the insensitive one, and each zone's fraction
/// is over *its own* pixel count, not the frame's.
#[tokio::test]
async fn per_zone_sensitivities_apply_independently() {
    let zones = || {
        vec![
            MotionZone {
                name: "insensitive-left".to_string(),
                // 50% of the zone must change: an 80x40 block (11% of the
                // half-frame zone) can never fire it.
                sensitivity: 0.5,
                polygon: rect(0.0, 0.0, 0.5, 1.0),
            },
            MotionZone {
                name: "sensitive-right".to_string(),
                sensitivity: 0.01,
                polygon: rect(0.5, 0.0, 1.0, 1.0),
            },
        ]
    };
    // Block in the insensitive left zone: 11% < 50%, no zone fires.
    let g = zoned_gate(zones());
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block_at(100, 200, 40, 40, 80, 40)).await,
        MotionDecision::Skip
    );

    // The identical block in the sensitive right zone: 11% >= 1%, fires and
    // confirms.
    let g = zoned_gate(zones());
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block_at(100, 200, 200, 40, 80, 40)).await,
        MotionDecision::Record
    );
}

/// Overlapping zones are legal: a pixel in two zones contributes to both
/// fractions independently, and either zone firing is sufficient.
#[tokio::test]
async fn overlapping_zones_either_firing_is_sufficient() {
    let g = zoned_gate(vec![
        MotionZone {
            name: "wide-insensitive".to_string(),
            sensitivity: 0.9,
            polygon: rect(0.0, 0.0, 1.0, 1.0),
        },
        MotionZone {
            name: "tight-sensitive".to_string(),
            sensitivity: 0.02,
            // Tight box around the block below.
            polygon: rect(0.1, 0.2, 0.4, 0.5),
        },
    ]);
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block_at(100, 200, 40, 40, 80, 40)).await,
        MotionDecision::Record
    );
}

/// A global illumination step is rejected by SSIM refinement in the zoned
/// path exactly as in the whole-frame path.
#[tokio::test]
async fn zoned_global_illumination_step_is_rejected_by_ssim() {
    let g = zoned_gate(vec![MotionZone {
        name: "left".to_string(),
        sensitivity: 0.02,
        polygon: rect(0.0, 0.0, 0.5, 1.0),
    }]);
    observe_and_decide(&g, 0.0, &textured(64)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &textured(104)).await,
        MotionDecision::Skip
    );
}

/// While `Active`, each zone's sensitivity is halved (the hysteresis applies
/// per zone): sustained weak motion inside the zone holds the gate open past
/// the cooldown but can never arm it from Idle.
#[tokio::test]
async fn zone_hysteresis_halves_the_zone_sensitivity() {
    let zone = || {
        vec![MotionZone {
            name: "left".to_string(),
            // 80x40 block = 11.1% of the half-frame zone. Arm bar 15%,
            // hold bar 7.5%: weak motion holds but cannot arm.
            sensitivity: 0.15,
            polygon: rect(0.0, 0.0, 0.5, 1.0),
        }]
    };
    let weak = with_block_at(100, 200, 40, 40, 80, 40);
    let strong = with_block_at(100, 200, 0, 0, 160, 90); // 50% of the zone

    // From Idle, weak motion never arms.
    let g = zoned_gate(zone());
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &weak).await,
        MotionDecision::Skip
    );

    // Armed by strong motion, weak alternation holds far past the cooldown.
    let g = zoned_gate(zone());
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &strong).await,
        MotionDecision::Record
    );
    let released = flat(100);
    let mut pts = 4.0;
    for i in 0..10 {
        let img = if i % 2 == 0 { &released } else { &weak };
        assert_eq!(
            observe_and_decide(&g, pts, img).await,
            MotionDecision::Record,
            "weak in-zone motion at t={pts} must hold the gate open"
        );
        pts += 2.0;
    }
}

/// A source smaller than the analysis buffer rebuilds the zone masks at the
/// actual analysis dimensions, so normalized zones keep meaning the same
/// fraction of the frame.
#[tokio::test]
async fn small_source_rebuilds_masks_at_native_dimensions() {
    let zones = || {
        vec![MotionZone {
            name: "left".to_string(),
            sensitivity: 0.02,
            polygon: rect(0.0, 0.0, 0.5, 1.0),
        }]
    };
    let small_flat = DynamicImage::ImageLuma8(GrayImage::from_pixel(160, 90, image::Luma([100])));
    let small_block_left = DynamicImage::ImageLuma8(GrayImage::from_fn(160, 90, |x, y| {
        // 40x20 checkerboard block at (20, 20): inside the left half.
        if (20..60).contains(&x) && (20..40).contains(&y) {
            image::Luma([if (x / 4 + y / 4) % 2 == 0 { 30 } else { 220 }])
        } else {
            image::Luma([100])
        }
    }));
    let small_block_right = DynamicImage::ImageLuma8(GrayImage::from_fn(160, 90, |x, y| {
        if (100..140).contains(&x) && (20..40).contains(&y) {
            image::Luma([if (x / 4 + y / 4) % 2 == 0 { 30 } else { 220 }])
        } else {
            image::Luma([100])
        }
    }));
    let g = zoned_gate(zones());
    observe_and_decide(&g, 0.0, &small_flat).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &small_block_left).await,
        MotionDecision::Record
    );
    let g = zoned_gate(zones());
    observe_and_decide(&g, 0.0, &small_flat).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &small_block_right).await,
        MotionDecision::Skip
    );
}

// ---------------------------------------------------------------------------
// Audio-triggered force-open (S68; [stream/recording] "Audio-triggered
// force-open", cv/audio.md "Audio-triggered recording")
// ---------------------------------------------------------------------------

/// S68 Verify: `force_open` records unconditionally on a visually static
/// scene — every frame kind, keyframe or not — and after the cooldown the
/// gate returns to its normal visual decision with no state carried over.
/// The window is over frame arrival, so the frames carry their own
/// `received_at` and no clock is raced.
#[tokio::test]
async fn force_open_records_a_static_scene_then_releases_after_cooldown() {
    let ms = jiff::SignedDuration::from_millis;
    let g = gate();
    // Static scene: seeded and Idle.
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &flat(100)).await,
        MotionDecision::Skip
    );

    let armed = Timestamp::now();
    g.force_open(armed, Duration::from_millis(80));
    // While armed: keyframes and inter-frames both record, with no analysis
    // rendezvous (the CV feed has not covered these PTS values at all).
    let keyframe = MediaFrame {
        received_at: armed + ms(10),
        ..keyframe_at(4.0)
    };
    assert_eq!(g.decide(&keyframe).await.unwrap(), MotionDecision::Record);
    assert_eq!(
        g.decide(&inter_frame_received(4.1, armed + ms(20)))
            .await
            .unwrap(),
        MotionDecision::Record
    );

    // After expiry: back to the normal visual decision — the scene is still
    // static, so Skip.
    let keyframe = MediaFrame {
        received_at: armed + ms(120),
        ..keyframe_at(6.0)
    };
    g.observe_keyframe(keyframe.pts, &flat(100));
    assert_eq!(g.decide(&keyframe).await.unwrap(), MotionDecision::Skip);
}

/// A further qualifying event inside a live window extends it to its own
/// end, rather than restarting or shortening it.
#[tokio::test]
async fn force_open_rearming_extends_the_window() {
    let ms = jiff::SignedDuration::from_millis;
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    let armed = Timestamp::now();
    g.force_open(armed, Duration::from_millis(40));
    // Re-armed 25ms in: the window now runs to 105ms.
    g.force_open(armed + ms(25), Duration::from_millis(80));
    // 75ms after the first arm (past its 40ms), inside the re-armed window.
    assert_eq!(
        g.decide(&inter_frame_received(1.0, armed + ms(75)))
            .await
            .unwrap(),
        MotionDecision::Record
    );
    assert_eq!(
        g.decide(&inter_frame_received(2.0, armed + ms(105)))
            .await
            .unwrap(),
        MotionDecision::Skip
    );
}

/// The override is one-way: it can never close an already-Active gate, and
/// its expiry does not disturb the visual state machine.
#[tokio::test]
async fn force_open_never_closes_an_active_gate() {
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    // Real visual motion arms the gate.
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
    // An empty force-open window must not flip the verdict.
    g.force_open(Timestamp::now(), Duration::ZERO);
    assert_eq!(
        g.decide(&inter_frame_at(3.0)).await.unwrap(),
        MotionDecision::Record,
        "the visual Active state stands on its own"
    );
}

/// An inter-frame at `pts_secs` that reached ingest at `at`.
fn inter_frame_received(pts_secs: f64, at: Timestamp) -> MediaFrame {
    MediaFrame {
        received_at: at,
        ..inter_frame_at(pts_secs)
    }
}

/// #110: a recorder lagging ingest by more than the cooldown decides each
/// frame after the force-open window has elapsed on the wall clock. The
/// window must hold for the frames that *arrived* inside it, and only for
/// them: a frame that arrived before the sound is not forced open just
/// because it is decided while the window is live.
#[tokio::test(start_paused = true)]
async fn a_lagging_recorder_keys_the_force_open_window_on_frame_arrival() {
    const COOLDOWN: Duration = Duration::from_millis(80);
    const LAG: Duration = Duration::from_millis(200);
    let ms = jiff::SignedDuration::from_millis;
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;
    assert_eq!(
        observe_and_decide(&g, 2.0, &flat(100)).await,
        MotionDecision::Skip
    );

    let armed = Timestamp::now();
    g.force_open(armed, COOLDOWN);
    assert_eq!(
        g.decide(&inter_frame_received(2.1, armed - ms(1)))
            .await
            .unwrap(),
        MotionDecision::Skip,
        "a frame that arrived before the sound is not forced open"
    );

    tokio::time::advance(COOLDOWN + LAG).await;
    for (pts, offset, expected) in [
        (2.2, 0, MotionDecision::Record),
        (2.3, 40, MotionDecision::Record),
        (2.4, 79, MotionDecision::Record),
        (2.5, 80, MotionDecision::Skip),
        (2.6, 200, MotionDecision::Skip),
    ] {
        assert_eq!(
            g.decide(&inter_frame_received(pts, armed + ms(offset)))
                .await
                .unwrap(),
            expected,
            "a frame that arrived {offset}ms after the arm"
        );
    }
}

/// Later arms extend coverage rather than replace it: a lagging recorder
/// still owes the frames of an earlier window, so a second sound neither
/// shortens an overlapping window nor erases a disjoint one.
#[tokio::test(start_paused = true)]
async fn a_lagging_recorder_keeps_every_armed_window() {
    const COOLDOWN: Duration = Duration::from_millis(80);
    let ms = jiff::SignedDuration::from_millis;
    let g = gate();
    observe_and_decide(&g, 0.0, &flat(100)).await;

    let armed = Timestamp::now();
    // Overlapping: [0, 80) and [50, 130) cover [0, 130).
    g.force_open(armed, COOLDOWN);
    g.force_open(armed + ms(50), COOLDOWN);
    // Disjoint: [300, 380).
    g.force_open(armed + ms(300), COOLDOWN);
    tokio::time::advance(Duration::from_secs(1)).await;

    for (pts, offset, expected) in [
        (1.0, 10, MotionDecision::Record),
        (1.1, 100, MotionDecision::Record),
        (1.2, 129, MotionDecision::Record),
        (1.3, 130, MotionDecision::Skip),
        (1.4, 250, MotionDecision::Skip),
        (1.5, 300, MotionDecision::Record),
        (1.6, 379, MotionDecision::Record),
        (1.7, 380, MotionDecision::Skip),
    ] {
        assert_eq!(
            g.decide(&inter_frame_received(pts, armed + ms(offset)))
                .await
                .unwrap(),
            expected,
            "a frame that arrived {offset}ms after the first arm"
        );
    }
}

// ---------------------------------------------------------------------------
// Fail-open latch ([stream/recording] D11): a starved gated camera records.
// ---------------------------------------------------------------------------

/// An H.265 keyframe on a stream the analysis backend cannot decode.
fn hevc_keyframe_at(pts_secs: f64) -> MediaFrame {
    MediaFrame {
        kind: FrameKind::Video(VideoCodec::H265),
        ..keyframe_at(pts_secs)
    }
}

fn cpu_capability() -> AnalysisCapability {
    AnalysisCapability {
        backend: "openh264".to_string(),
        codecs: vec![VideoCodec::H264],
    }
}

/// The defect this latch fixes: a gated camera whose analysis feed never
/// delivers a single verdict held `Idle` forever and recorded nothing. After
/// [`STARVATION_FAIL_OPEN_KEYFRAMES`] consecutive keyframe rendezvous
/// timeouts with no verdict ever, the gate latches open and every frame —
/// keyframe or inter-frame — records, permanently for the gate's lifetime.
#[tokio::test(start_paused = true)]
async fn starved_gate_latches_open_after_pinned_threshold_and_records() {
    let g = gate();
    // Every keyframe before the pinned threshold times out and holds the
    // initial Idle verdict: the frames are skipped.
    for i in 0..STARVATION_FAIL_OPEN_KEYFRAMES - 1 {
        assert_eq!(
            g.decide(&keyframe_at(f64::from(i) * 2.0)).await.unwrap(),
            MotionDecision::Skip,
            "keyframe {i} precedes the latch threshold"
        );
    }
    // The Nth consecutive timeout latches the gate open.
    assert_eq!(
        g.decide(&keyframe_at(20.0)).await.unwrap(),
        MotionDecision::Record,
        "the {STARVATION_FAIL_OPEN_KEYFRAMES}th timeout latches fail-open"
    );
    // Latched: everything records, with no rendezvous wait, forever.
    assert_eq!(
        g.decide(&keyframe_at(22.0)).await.unwrap(),
        MotionDecision::Record
    );
    assert_eq!(
        g.decide(&inter_frame_at(22.5)).await.unwrap(),
        MotionDecision::Record
    );
}

/// A gate whose analysis feed has delivered even one verdict is lagging, not
/// starved: rendezvous timeouts hold the last verdict (the pre-latch
/// behavior) and never latch, no matter how many accumulate.
#[tokio::test(start_paused = true)]
async fn working_feed_is_unaffected_by_the_latch() {
    let g = gate();
    // One analyzed keyframe: the feed works; static scene, verdict Idle.
    assert_eq!(
        observe_and_decide(&g, 0.0, &flat(100)).await,
        MotionDecision::Skip
    );
    // Far more than the threshold of subsequent rendezvous timeouts.
    for i in 1..=(STARVATION_FAIL_OPEN_KEYFRAMES * 2) {
        assert_eq!(
            g.decide(&keyframe_at(f64::from(i) * 2.0)).await.unwrap(),
            MotionDecision::Skip,
            "a lagging (not starved) feed holds the last verdict at keyframe {i}"
        );
    }
    // The gate still works normally: real motion arms it.
    assert_eq!(
        observe_and_decide(&g, 100.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
}

/// A stream codec the analysis backend cannot decode at all fails open on
/// the **first** frame — the feed can never deliver a verdict, so waiting
/// out the starvation threshold would only lose footage.
#[tokio::test]
async fn unanalyzable_codec_fails_open_on_the_first_frame() {
    let g = LumaDeltaGate::new(falcon_core::CameraId::new(), LumaDeltaConfig::default())
        .with_analysis_capability(cpu_capability());
    // No analysis ever arrives; no timeout is waited either — the verdict is
    // immediate (this test has no paused clock: a rendezvous wait would
    // stall it for real).
    assert_eq!(
        g.decide(&hevc_keyframe_at(0.0)).await.unwrap(),
        MotionDecision::Record
    );
    assert_eq!(
        g.decide(&inter_frame_at(0.5)).await.unwrap(),
        MotionDecision::Record,
        "the codec latch is permanent, not per-frame"
    );
}

/// A supported codec with the capability installed behaves exactly as
/// before: the capability check is a no-op on analyzable streams.
#[tokio::test]
async fn analyzable_codec_with_capability_is_unaffected() {
    let g = LumaDeltaGate::new(falcon_core::CameraId::new(), LumaDeltaConfig::default())
        .with_analysis_capability(cpu_capability());
    assert_eq!(
        observe_and_decide(&g, 0.0, &flat(100)).await,
        MotionDecision::Skip
    );
    assert_eq!(
        observe_and_decide(&g, 2.0, &with_block(100, 200, 80, 40)).await,
        MotionDecision::Record
    );
}

/// The latch transition is edge-triggered: driving the gate far past the
/// starvation threshold emits exactly ONE
/// `falcon_motion_gate_fail_open_total` event (and, with it, one WARN — they
/// are emitted together in the same transition).
#[test]
fn starvation_latch_emits_exactly_one_fail_open_event() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let camera_id = falcon_core::CameraId::new();
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let g = LumaDeltaGate::new(camera_id, LumaDeltaConfig::default());
            for i in 0..STARVATION_FAIL_OPEN_KEYFRAMES * 3 {
                let _ = g.decide(&keyframe_at(f64::from(i) * 2.0)).await.unwrap();
            }
        });
    });

    let events: Vec<(String, String, u64)> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _unit, _desc, value)| {
            let (kind, key) = key.into_parts();
            if kind != metrics_util::MetricKind::Counter
                || key.name() != "falcon_motion_gate_fail_open_total"
            {
                return None;
            }
            let label = |name: &str| {
                key.labels()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_owned())
            };
            match value {
                DebugValue::Counter(v) => Some((label("camera")?, label("reason")?, v)),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        events,
        vec![(camera_id.to_string(), "starvation".to_owned(), 1)],
        "the latch fires exactly once, never per keyframe"
    );
}

/// Same edge-trigger guarantee for the codec half of the latch.
#[test]
fn codec_latch_emits_exactly_one_fail_open_event() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let camera_id = falcon_core::CameraId::new();
    metrics::with_local_recorder(&recorder, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let g = LumaDeltaGate::new(camera_id, LumaDeltaConfig::default())
                .with_analysis_capability(cpu_capability());
            for i in 0..5 {
                let _ = g.decide(&hevc_keyframe_at(f64::from(i))).await.unwrap();
            }
        });
    });

    let total: u64 = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _unit, _desc, value)| {
            let (kind, key) = key.into_parts();
            if kind != metrics_util::MetricKind::Counter
                || key.name() != "falcon_motion_gate_fail_open_total"
            {
                return None;
            }
            assert!(
                key.labels()
                    .any(|l| l.key() == "reason" && l.value() == "unsupported_codec"),
                "the codec latch reports reason=unsupported_codec"
            );
            match value {
                DebugValue::Counter(v) => Some(v),
                _ => None,
            }
        })
        .sum();
    assert_eq!(total, 1, "the codec latch fires exactly once");
}
