#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::time::Duration;

use proptest::prelude::*;

use super::*;
use crate::analysis::decode::SubstreamDecoder;
use crate::analysis::test_stream::moving_square_stream;

const W: u32 = 640;
const H: u32 = 360;

/// Time between the test camera's frames: the default five a second.
const FRAME: Duration = Duration::from_millis(200);

/// A checkerboard scene, `base` and 30 above it.
fn scene(base: u8) -> Vec<u8> {
    (0..W * H)
        .map(|i| base + (((i / W / 8 + i % W / 8) % 2) as u8) * 30)
        .collect()
}

/// `luma` with the square of `side` at `(x, y)` painted `value`.
fn with_square(mut luma: Vec<u8>, (x, y, side): (u32, u32, u32), value: u8) -> Vec<u8> {
    for row in y..(y + side).min(H) {
        let start = (row * W + x) as usize;
        luma[start..start + side.min(W - x) as usize].fill(value);
    }
    luma
}

/// The regions `d` picks for `motion` alone.
fn regions_of(d: &MotionRegionDetector, motion: &[PixelRect], w: u32, h: u32) -> Vec<PixelRect> {
    let targets = RegionTargets {
        motion,
        ..RegionTargets::default()
    };
    d.regions(&targets, w, h)
}

/// A detector watching a camera that sends a frame every [`FRAME`].
struct Camera {
    detector: MotionRegionDetector,
    now: Duration,
    masked: Option<Vec<bool>>,
}

impl Camera {
    fn new(config: MotionRegionConfig) -> Self {
        Self {
            detector: MotionRegionDetector::new(config),
            now: Duration::ZERO,
            masked: None,
        }
    }

    fn sees(&mut self, luma: &[u8]) -> Vec<PixelRect> {
        self.sees_sized(luma, W, H)
    }

    fn sees_sized(&mut self, luma: &[u8], width: u32, height: u32) -> Vec<PixelRect> {
        let chroma = ((width / 2) * (height / 2)) as usize;
        let mut luma = luma.to_vec();
        if let Some(masked) = &self.masked {
            for (value, masked) in luma.iter_mut().zip(masked) {
                *value = if *masked { 16 } else { *value };
            }
        }
        let frame = YuvFrame::from_planes(
            width,
            height,
            luma,
            vec![128; chroma],
            vec![128; chroma],
            self.now,
        )
        .unwrap();
        self.now += FRAME;
        let motion = self.detector.detect_masked(&frame, self.masked.as_deref());
        regions_of(&self.detector, &motion, width, height)
    }

    /// Show `luma` until calibration is over; nothing may be reported.
    fn calibrate(&mut self, luma: &[u8]) {
        for _ in 0..=frames(self.detector.config.calibration) {
            assert!(self.sees(luma).is_empty());
        }
    }
}

/// Frames the test camera sends in `time`.
fn frames(time: Duration) -> u32 {
    (time.as_millis() / FRAME.as_millis()) as u32
}

/// Reports from the second frame on, on any motion in it: for the tests of
/// what a region covers rather than of when it is reported.
fn immediate() -> MotionRegionConfig {
    MotionRegionConfig {
        calibration: Duration::ZERO,
        min_frames: 1,
        ..MotionRegionConfig::default()
    }
}

#[test]
fn the_first_frame_only_learns() {
    let mut c = Camera::new(immediate());
    assert!(
        c.sees(&with_square(scene(60), (100, 100, 40), 250))
            .is_empty()
    );
}

#[test]
fn a_static_scene_has_no_regions() {
    let mut c = Camera::new(immediate());
    for _ in 0..10 {
        assert!(c.sees(&scene(60)).is_empty());
    }
}

#[test]
fn a_new_object_yields_a_region_covering_it() {
    let mut c = Camera::new(immediate());
    c.sees(&scene(60));
    let regions = c.sees(&with_square(scene(60), (400, 200, 48), 250));
    assert_eq!(regions.len(), 1, "{regions:?}");
    let object = PixelRect::new(400, 200, 48, 48);
    assert!(
        regions[0].contains(&object),
        "{regions:?} must contain {object:?}"
    );
    // Squared to the detector's input, clamped to the frame height.
    assert_eq!(regions[0].width, 320);
    assert_eq!(regions[0].height, 320);
}

/// Motion during calibration is learnt, not reported; the first frame past
/// it counts.
#[test]
fn nothing_is_reported_until_calibrated() {
    let config = MotionRegionConfig {
        min_frames: 1,
        ..MotionRegionConfig::default()
    };
    let calibration = frames(config.calibration);
    let mut c = Camera::new(config);
    let moving = |i: u32| with_square(scene(60), (40 + i * 60, 160, 40), 250);
    for i in 0..calibration {
        assert!(c.sees(&moving(i)).is_empty(), "frame {i} calibrates");
    }
    assert!(!c.sees(&moving(calibration)).is_empty());
}

/// What was in view only as calibration began is forgotten by its end.
#[test]
fn a_scene_that_settles_while_calibrating_yields_nothing() {
    let mut c = Camera::new(MotionRegionConfig {
        min_frames: 1,
        ..MotionRegionConfig::default()
    });
    c.sees(&with_square(scene(60), (400, 200, 48), 160));
    c.calibrate(&scene(60));
    assert_eq!(c.detector.lightswitch_resets(), 0);
}

/// After a pause the scene may be another one, so it is learnt afresh:
/// what appeared meanwhile is background, and what moves next is found.
#[test]
fn a_reset_calibrates_again() {
    let mut c = Camera::new(MotionRegionConfig::default());
    c.calibrate(&scene(60));
    c.detector.reset();
    let parked = with_square(scene(60), (400, 200, 48), 250);
    c.calibrate(&parked);
    let passer = with_square(parked, (100, 200, 48), 250);
    c.sees(&passer);
    assert_eq!(c.sees(&passer).len(), 1);
}

/// A background learnt at one frame size says nothing about another.
#[test]
fn a_new_frame_size_is_learnt_afresh() {
    let mut c = Camera::new(immediate());
    let flat = vec![100u8; (W * H) as usize];
    c.sees(&flat);
    // Turned upright, with an object already in view.
    let upright = |y: u32| -> Vec<u8> {
        (0..W * H)
            .map(|i| {
                let (row, col) = (i / H, i % H);
                let object = (y..y + 48).contains(&row) && (100..148).contains(&col);
                if object { 250 } else { 100 }
            })
            .collect()
    };
    assert!(c.sees_sized(&upright(60), H, W).is_empty());
    assert!(c.sees_sized(&upright(60), H, W).is_empty());
    let regions = c.sees_sized(&upright(500), H, W);
    let object = PixelRect::new(100, 500, 48, 48);
    assert!(regions.iter().any(|r| r.contains(&object)), "{regions:?}");
}

/// A light switched on is no motion: the background starts over, and what
/// moves once it is learnt again is found.
#[test]
fn a_global_brightness_step_recalibrates_instead_of_reporting() {
    let mut c = Camera::new(MotionRegionConfig::default());
    c.calibrate(&scene(60));
    assert_eq!(c.detector.lightswitch_resets(), 0);

    let walker = |i: u32| with_square(scene(140), (40 + i * 60, 160, 40), 250);
    assert!(c.sees(&scene(140)).is_empty());
    assert_eq!(c.detector.lightswitch_resets(), 1);
    // Recalibrating: even an object is not reported yet.
    for i in 1..frames(c.detector.config.calibration) {
        assert!(c.sees(&walker(i)).is_empty(), "frame {i} recalibrates");
    }
    assert!(!(0..3).map(|i| c.sees(&walker(i))).all(|r| r.is_empty()));
    assert_eq!(c.detector.lightswitch_resets(), 1);
}

/// A change over less than the lightswitch share is motion, over more of it
/// is lighting.
#[test]
fn the_lightswitch_share_is_configurable() {
    let lower_half: Vec<u8> = scene(60)
        .into_iter()
        .enumerate()
        .map(|(i, v)| if i as u32 / W >= H / 2 { v + 80 } else { v })
        .collect();
    for (fraction, resets) in [(0.4, 1), (0.6, 0)] {
        let mut c = Camera::new(MotionRegionConfig {
            lightswitch_fraction: fraction,
            ..immediate()
        });
        c.sees(&scene(60));
        assert_eq!(c.sees(&lower_half).is_empty(), resets == 1);
        assert_eq!(c.detector.lightswitch_resets(), resets, "at {fraction}");
    }
}

/// Masked pixels never change, so the lightswitch share is taken of the
/// rest: a light switched on is still recognised with most of the frame
/// masked, and a frame wholly masked is simply still.
#[test]
fn a_brightness_step_is_recognised_around_a_mask() {
    let mut c = Camera::new(immediate());
    c.masked = Some((0..W * H).map(|i| i % W < W * 3 / 4).collect());
    c.sees(&scene(60));
    assert!(c.sees(&scene(140)).is_empty());
    assert_eq!(c.detector.lightswitch_resets(), 1);

    let mut c = Camera::new(immediate());
    c.masked = Some(vec![true; (W * H) as usize]);
    c.sees(&scene(60));
    assert!(c.sees(&scene(140)).is_empty());
    assert_eq!(c.detector.lightswitch_resets(), 0);
}

/// Someone filling a doorway, all that a large mask leaves, is motion and
/// not a light.
#[test]
fn a_person_filling_a_small_unmasked_view_is_motion() {
    let mut c = Camera::new(immediate());
    c.masked = Some((0..W * H).map(|i| i % W < W * 7 / 8).collect());
    c.sees(&scene(60));
    let person = with_square(scene(60), (W * 7 / 8, 40, H - 40), 250);
    assert!(!c.sees(&person).is_empty());
    assert_eq!(c.detector.lightswitch_resets(), 0);
}

/// The motion area is the share of what can be seen that moved: masking half
/// the frame doubles it, and two objects far apart add up without the gap
/// between them.
#[test]
fn the_motion_area_is_the_moving_share_of_the_unmasked_frame() {
    let area = |masked: Option<Vec<bool>>, squares: &[(u32, u32, u32)]| {
        let mut c = Camera::new(immediate());
        c.masked = masked;
        c.sees(&scene(60));
        let luma = squares
            .iter()
            .fold(scene(60), |luma, s| with_square(luma, *s, 250));
        c.sees(&luma);
        c.detector.motion_area()
    };
    let one = area(None, &[(400, 100, 80)]);
    let square = 80.0 * 80.0 / (W * H) as f32;
    // Cells the square only touches count whole.
    assert!((square..square * 2.0).contains(&one), "{one} of {square}");

    let left: Vec<bool> = (0..W * H).map(|i| i % W < W / 2).collect();
    let half = area(Some(left.clone()), &[(400, 100, 80)]);
    assert!((half / one - 2.0).abs() < 0.1, "{half} against {one}");
    assert!(area(Some(left), &[(100, 100, 80)]).abs() < f32::EPSILON);

    let two = area(None, &[(400, 100, 80), (80, 100, 80)]);
    assert!((two / one - 2.0).abs() < 0.2, "{two} against {one}");
}

/// What is not reported as motion is no activity: not the learning, not a
/// light switched on, not a first frame of change; nor is it remembered.
#[test]
fn an_unreported_change_has_no_motion_area() {
    let mut c = Camera::new(MotionRegionConfig::default());
    let still = |c: &Camera| c.detector.motion_area().abs() < f32::EPSILON;
    c.calibrate(&scene(60));
    let walker = |i: u32| with_square(scene(60), (40 + i * 60, 160, 40), 250);
    c.sees(&walker(0));
    assert!(still(&c), "one frame of change");
    c.sees(&walker(1));
    assert!(!still(&c));
    c.sees(&scene(60));
    assert!(still(&c), "motion ended");
    c.sees(&walker(2));
    c.sees(&walker(3));
    assert!(!still(&c));
    c.sees(&scene(180));
    assert_eq!(c.detector.lightswitch_resets(), 1);
    assert!(still(&c), "a light switched on");
}

/// An object put down is reported for the static time and no longer, and
/// something moving past it afterwards still is.
#[test]
fn a_static_object_is_absorbed() {
    let mut c = Camera::new(MotionRegionConfig::default());
    let parked = with_square(scene(60), (400, 200, 48), 250);
    let window = frames(c.detector.config.static_time);
    c.calibrate(&scene(60));
    assert!(c.sees(&parked).is_empty(), "one frame is not enough");
    for i in 1..=window {
        assert!(!c.sees(&parked).is_empty(), "still new at frame {i}");
    }
    for i in 0..window {
        assert!(c.sees(&parked).is_empty(), "absorbed, {i} frames on");
    }
    let passer = with_square(parked, (100, 200, 48), 250);
    c.sees(&passer);
    assert_eq!(c.sees(&passer).len(), 1);
}

/// Only an unbroken change is absorbed: something that comes and goes stays
/// motion however long it goes on.
#[test]
fn an_intermittent_change_is_never_absorbed() {
    let mut c = Camera::new(immediate());
    let empty = scene(60);
    c.sees(&empty);
    let there = with_square(scene(60), (400, 200, 48), 250);
    for i in 0..3 * frames(c.detector.config.static_time) {
        let gone = i % 5 == 4;
        let regions = c.sees(if gone { &empty } else { &there });
        assert_eq!(regions.is_empty(), gone, "frame {i}");
    }
}

/// An object that crosses the frame leaves no motion behind it.
#[test]
fn a_passing_object_leaves_no_ghost() {
    let mut c = Camera::new(immediate());
    c.sees(&scene(60));
    for i in 0..40 {
        // Two pixels a frame: any one place stays covered for seconds.
        let regions = c.sees(&with_square(scene(60), (200 + 2 * i, 160, 48), 250));
        assert_eq!(regions.len(), 1, "frame {i}");
    }
    assert!(c.sees(&scene(60)).is_empty());
}

/// A flicker shorter than the minimum yields nothing, and starts the count
/// again.
#[test]
fn regions_need_consecutive_motion_frames() {
    let mut c = Camera::new(MotionRegionConfig {
        min_frames: 3,
        ..immediate()
    });
    c.sees(&scene(60));
    let object = with_square(scene(60), (400, 200, 48), 250);
    for _ in 0..4 {
        assert!(c.sees(&object).is_empty());
        assert!(c.sees(&object).is_empty());
        assert!(c.sees(&scene(60)).is_empty());
    }
    assert!(c.sees(&object).is_empty());
    assert!(c.sees(&object).is_empty());
    assert_eq!(c.sees(&object).len(), 1);
    assert_eq!(c.sees(&object).len(), 1);
}

/// A slow lighting drift far larger in total than the threshold is followed
/// by the background, not reported.
#[test]
fn slow_drift_is_followed() {
    let mut c = Camera::new(MotionRegionConfig::default());
    for i in 0..600 {
        // One level every two seconds.
        assert!(c.sees(&scene(60 + (i / 10) as u8)).is_empty(), "frame {i}");
    }
    assert_eq!(c.detector.lightswitch_resets(), 0);
}

/// A scene of one grey.
fn flat_scene() -> Vec<u8> {
    vec![100; (W * H) as usize]
}

/// [`flat_scene`] with its upper half spanning the luma range.
fn vivid_scene() -> Vec<u8> {
    (0..W * H)
        .map(|i| match i / W {
            row if row < H / 4 => 10,
            row if row < H / 2 => 245,
            _ => 100,
        })
        .collect()
}

/// Contrast normalisation asks more of a scene that spans the luma range
/// than of a flat one: the same faint square is motion only in the latter.
#[test]
fn contrast_raises_the_threshold() {
    let (flat, vivid) = (flat_scene(), vivid_scene());
    let found = |scene: &[u8], normalize_contrast| {
        let mut c = Camera::new(MotionRegionConfig {
            normalize_contrast,
            ..immediate()
        });
        c.sees(scene);
        !c.sees(&with_square(scene.to_vec(), (400, 240, 48), 118))
            .is_empty()
    };
    assert!(found(&flat, true));
    assert!(!found(&vivid, true));
    assert!(found(&vivid, false));
}

/// The change needed follows the scene's contrast as it changes, without
/// the background starting over.
#[test]
fn the_threshold_follows_the_contrast() {
    for (before, after, seen) in [
        (flat_scene(), vivid_scene(), false),
        (vivid_scene(), flat_scene(), true),
    ] {
        let mut c = Camera::new(immediate());
        c.sees(&before);
        for _ in 0..frames(Duration::from_secs(60)) {
            c.sees(&after);
        }
        assert!(c.sees(&after).is_empty(), "absorbed");
        let faint = with_square(after, (400, 240, 48), 118);
        assert_eq!(!c.sees(&faint).is_empty(), seen);
        assert_eq!(c.detector.lightswitch_resets(), 0);
    }
}

/// Calibration learns the contrast as fast as the scene: extremes that go
/// while it runs no longer raise the change needed at its end.
#[test]
fn the_contrast_settles_while_calibrating() {
    let mut c = Camera::new(MotionRegionConfig {
        min_frames: 1,
        ..MotionRegionConfig::default()
    });
    c.sees(&vivid_scene());
    c.calibrate(&flat_scene());
    let faint = with_square(flat_scene(), (400, 240, 48), 118);
    assert_eq!(c.sees(&faint).len(), 1);
    assert_eq!(c.detector.lightswitch_resets(), 0);
}

/// Masked pixels are blanked to black, which is no part of the scene's
/// contrast: a faint object beside a mask is seen as without one.
#[test]
fn a_mask_adds_no_contrast() {
    let bright = vec![230u8; (W * H) as usize];
    let mut c = Camera::new(immediate());
    c.masked = Some((0..W * H).map(|i| i % W < W / 2).collect());
    c.sees(&bright);
    assert_eq!(c.sees(&with_square(bright, (480, 200, 48), 212)).len(), 1);
}

/// Clipping to the scene's levels must not hide what is brighter than all
/// of it: a torch in front of a dark scene's brightest wall is motion.
#[test]
fn an_object_brighter_than_the_scene_is_seen_on_its_brightest_surface() {
    let night: Vec<u8> = (0..W * H)
        .map(|i| if i % W < W / 2 { 20 } else { 40 })
        .collect();
    let mut c = Camera::new(immediate());
    c.sees(&night);
    assert_eq!(c.sees(&with_square(night, (480, 200, 48), 235)).len(), 1);
}

/// Change among highlights far above the scene's levels, like glare on a
/// lamp, is clipped away.
#[test]
fn flicker_within_a_highlight_is_clipped() {
    let lamp = |value| with_square(scene(60), (300, 100, 32), value);
    for (normalize_contrast, seen) in [(true, false), (false, true)] {
        let mut c = Camera::new(MotionRegionConfig {
            normalize_contrast,
            ..immediate()
        });
        c.sees(&lamp(215));
        assert_eq!(!c.sees(&lamp(250)).is_empty(), seen);
    }
}

#[test]
fn tiny_changes_are_noise() {
    let mut c = Camera::new(immediate());
    c.sees(&scene(60));
    assert!(
        c.sees(&with_square(scene(60), (300, 100, 2), 250))
            .is_empty()
    );
}

#[test]
fn distant_objects_yield_separate_regions_up_to_the_cap() {
    let mut c = Camera::new(MotionRegionConfig {
        min_side: 64,
        max_regions: 2,
        ..immediate()
    });
    c.sees(&scene(60));
    // The first two are near each other; the third is far from both, so the
    // cap merges the near pair and leaves the far one alone.
    let luma = [(16, 16, 32), (112, 16, 32), (560, 300, 32)]
        .into_iter()
        .fold(scene(60), |luma, square| with_square(luma, square, 250));
    let regions = c.sees(&luma);
    assert_eq!(regions.len(), 2, "{regions:?}");
    for object in [
        PixelRect::new(16, 16, 32, 32),
        PixelRect::new(112, 16, 32, 32),
        PixelRect::new(560, 300, 32, 32),
    ] {
        assert!(
            regions.iter().any(|r| r.contains(&object)),
            "{object:?} not covered by {regions:?}"
        );
    }
}

/// End to end on decoded H.264: a square moving across a real encoded
/// stream is covered by a region in every frame after the first.
#[test]
fn decoded_motion_is_found() {
    let stream = moving_square_stream(W as usize, H as usize, 8, 40, |i| Some((40 + i * 60, 160)));
    let mut decoder = SubstreamDecoder::new().unwrap();
    let mut d = MotionRegionDetector::new(immediate());
    for (i, au) in stream.iter().enumerate() {
        let frame = decoder.decode(au, FRAME * i as u32, true).unwrap().unwrap();
        let motion = d.detect(&frame);
        let regions = regions_of(&d, &motion, W, H);
        if i == 0 {
            continue;
        }
        let object = PixelRect::new(40 + i as u32 * 60, 160, 40, 40);
        assert!(
            regions.iter().any(|r| r.contains(&object)),
            "frame {i}: {object:?} not covered by {regions:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Sensor noise that keeps every pixel within a band narrower than the
    /// threshold never yields a region or a reset, whatever the scene's
    /// contrast, the camera's resolution and the noise's distribution.
    #[test]
    fn noise_below_the_threshold_never_yields_regions(
        seed in any::<u64>(),
        threshold in 1u8..60,
        (width, height) in (16u32..400, 16u32..400),
        (dark, contrast) in (0u8..=120, 0u8..=75),
        normalize_contrast in any::<bool>(),
        extremes_only in any::<bool>(),
    ) {
        let mut d = MotionRegionDetector::new(MotionRegionConfig {
            luma_threshold: threshold,
            normalize_contrast,
            ..immediate()
        });
        // A small xorshift: one draw a pixel is too many for a strategy.
        let mut state = seed | 1;
        let mut noise = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let draw = (state >> 32) as u32;
            if extremes_only {
                (draw % 2) as u8 * (threshold - 1)
            } else {
                (draw % u32::from(threshold)) as u8
            }
        };
        for i in 0..8 {
            let luma = (0..width * height)
                .map(|p| dark + ((p / 32) % 2) as u8 * contrast + noise())
                .collect();
            let chroma = (width.div_ceil(2) * height.div_ceil(2)) as usize;
            let frame = YuvFrame::from_planes(
                width, height, luma, vec![128; chroma], vec![128; chroma], FRAME * i,
            ).unwrap();
            prop_assert!(d.detect(&frame).is_empty(), "frame {}", i);
        }
        prop_assert_eq!(d.lightswitch_resets(), 0);
    }
}

fn config(min_side: u32, max_regions: usize) -> MotionRegionConfig {
    MotionRegionConfig {
        min_side,
        max_regions,
        ..MotionRegionConfig::default()
    }
}

/// Up to `max` non-empty boxes inside the frame.
fn boxes(max: usize) -> impl Strategy<Value = Vec<PixelRect>> {
    let one = (0u32..W, 0u32..H, 1u32..200, 1u32..200)
        .prop_map(|(x, y, w, h)| PixelRect::new(x, y, w, h).clamp_to(W, H));
    prop::collection::vec(one, 0..=max)
}

/// A region's side is 1.35 times the longest side of what it holds, and the
/// model's size when that is larger.
#[test]
fn a_region_has_a_margin_and_at_least_the_model_size() {
    let around = |object: PixelRect| {
        let targets = RegionTargets {
            motion: &[object],
            ..RegionTargets::default()
        };
        select_regions(&config(100, 3), &targets, W, H)
    };
    assert_eq!(
        around(PixelRect::new(300, 100, 80, 200)),
        vec![PixelRect::new(205, 65, 270, 270)]
    );
    assert_eq!(
        around(PixelRect::new(300, 100, 20, 10)),
        vec![PixelRect::new(260, 55, 100, 100)]
    );
    // Longer than the frame is tall: the region spans the frame's height.
    assert_eq!(
        around(PixelRect::new(0, 100, 400, 50)),
        vec![PixelRect::new(0, 0, 540, 360)]
    );
}

/// Motion inside a tracked object's region adds nothing to infer; motion
/// away from it gets a region of its own.
#[test]
fn motion_a_track_covers_adds_no_region() {
    let tracks = [PixelRect::new(50, 50, 100, 100)];
    let select = |motion: &[PixelRect]| {
        let targets = RegionTargets {
            tracks: &tracks,
            motion,
            ..RegionTargets::default()
        };
        select_regions(&config(64, 3), &targets, W, H)
    };
    let alone = select(&[]);
    assert_eq!(alone, vec![PixelRect::new(33, 33, 135, 135)]);
    assert_eq!(select(&[PixelRect::new(40, 60, 32, 32)]), alone);
    let far = PixelRect::new(500, 200, 32, 32);
    let both = select(&[far]);
    assert_eq!(both.len(), 2);
    assert!(both.contains(&alone[0]) && both.iter().any(|r| r.contains(&far)));
}

/// Two parts of one object, or two small objects near each other, share a
/// region; two far apart keep the resolution of their own.
#[test]
fn near_boxes_share_a_region_and_far_ones_do_not() {
    let select = |b: PixelRect| {
        let targets = RegionTargets {
            motion: &[PixelRect::new(100, 100, 40, 40), b],
            ..RegionTargets::default()
        };
        select_regions(&config(160, 3), &targets, W, H).len()
    };
    assert_eq!(select(PixelRect::new(100, 180, 40, 40)), 1);
    assert_eq!(select(PixelRect::new(400, 100, 40, 40)), 2);
}

/// Stationary objects due a re-check are covered while there is room and
/// wait when there is none, rather than being squeezed in.
#[test]
fn a_recheck_waits_when_the_regions_are_taken() {
    let moving = [PixelRect::new(20, 20, 40, 40)];
    let parked = [
        PixelRect::new(300, 200, 40, 40),
        PixelRect::new(560, 20, 40, 40),
    ];
    let select = |max| {
        let targets = RegionTargets {
            motion: &moving,
            rechecks: &parked,
            ..RegionTargets::default()
        };
        select_regions(&config(64, max), &targets, W, H)
    };
    let covers = |regions: &[PixelRect], b: &PixelRect| regions.iter().any(|r| r.contains(b));
    let one = select(1);
    assert_eq!(one.len(), 1);
    assert!(covers(&one, &moving[0]));
    let two = select(2);
    assert!(covers(&two, &parked[0]) && !covers(&two, &parked[1]));
    let three = select(3);
    assert!(covers(&three, &parked[0]) && covers(&three, &parked[1]));
}

proptest! {
    /// Whatever the targets, regions stay inside the frame, number at most
    /// the cap, are square and at least the model's size wherever the frame
    /// allows it, and cover every motion box and every tracked box.
    #[test]
    fn regions_are_bounded_square_and_cover_their_targets(
        tracks in boxes(6),
        motion in boxes(12),
        rechecks in boxes(6),
        min_side in 16u32..400,
        max_regions in 1usize..5,
    ) {
        let config = config(min_side, max_regions);
        let targets = RegionTargets { tracks: &tracks, motion: &motion, rechecks: &rechecks };
        let regions = select_regions(&config, &targets, W, H);
        prop_assert!(regions.len() <= max_regions);
        for r in &regions {
            prop_assert!(r.right() <= W && r.bottom() <= H, "{:?}", r);
            prop_assert!(r.width >= min_side.min(W) && r.height >= min_side.min(H), "{:?}", r);
            // Square, or as tall as the frame and wider than that.
            prop_assert!(r.width == r.height || (r.height == H && r.width > H), "{:?}", r);
        }
        for b in tracks.iter().chain(&motion) {
            prop_assert!(regions.iter().any(|r| r.contains(b)), "{:?} uncovered by {:?}", b, regions);
        }
    }

    /// A re-check never costs a merge or the cap: the regions the tracks
    /// needed are no fewer with it, and still cover them.
    #[test]
    fn rechecks_only_take_free_room(
        tracks in boxes(6),
        rechecks in boxes(6),
        max_regions in 1usize..5,
    ) {
        let config = config(64, max_regions);
        let targets = RegionTargets { tracks: &tracks, ..RegionTargets::default() };
        let without = select_regions(&config, &targets, W, H);
        let with = select_regions(&config, &RegionTargets { rechecks: &rechecks, ..targets }, W, H);
        prop_assert!(with.len() >= without.len(), "{:?} then {:?}", without, with);
        prop_assert!(with.len() <= max_regions);
        for b in &tracks {
            prop_assert!(with.iter().any(|r| r.contains(b)));
        }
    }

    /// Whole-frame tiles (adr/0035) stay inside the frame, number at most
    /// the cap, are never smaller than the detector's input where the frame
    /// allows it, and leave no pixel uncovered.
    #[test]
    fn full_frame_tiles_cover_the_frame_within_the_cap(
        width in 1u32..2000,
        height in 1u32..1200,
        min_side in 1u32..700,
        max_regions in 0usize..6,
    ) {
        let tiles = full_frame_tiles(width, height, min_side, max_regions);
        prop_assert!(!tiles.is_empty());
        prop_assert!(tiles.len() <= max_regions.max(1), "{} tiles", tiles.len());
        for t in &tiles {
            prop_assert!(t.right() <= width && t.bottom() <= height, "{:?}", t);
            prop_assert!(t.width >= min_side.min(width), "{:?}", t);
            prop_assert!(t.height >= min_side.min(height), "{:?}", t);
        }
        // Coverage, checked on a lattice that includes the far edges.
        let xs = (0..width).step_by((width as usize / 37).max(1)).chain([width - 1]);
        for x in xs {
            let ys = (0..height).step_by((height as usize / 23).max(1)).chain([height - 1]);
            for y in ys {
                let px = PixelRect::new(x, y, 1, 1);
                prop_assert!(tiles.iter().any(|t| t.contains(&px)), "({}, {}) uncovered by {:?}", x, y, tiles);
            }
        }
    }
}

/// A 640x360 substream at a 320 input fits four 320 squares; under a
/// lower cap the side widens to the frame height, two overlapping
/// squares, and a cap of one is the whole frame.
#[test]
fn a_substream_tiles_into_squares_of_the_input_size() {
    let four = full_frame_tiles(640, 360, 320, 4);
    assert_eq!(four.len(), 4);
    assert!(four.iter().all(|t| t.width == 320 && t.height == 320));
    assert_eq!(
        full_frame_tiles(640, 360, 320, 3),
        vec![
            PixelRect::new(0, 0, 360, 360),
            PixelRect::new(280, 0, 360, 360)
        ]
    );
    assert_eq!(
        full_frame_tiles(640, 360, 320, 1),
        vec![PixelRect::new(0, 0, 640, 360)]
    );
    assert!(full_frame_tiles(0, 360, 320, 3).is_empty());
}
