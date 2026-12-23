#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::time::Duration;

use proptest::prelude::*;

use super::*;
use crate::analysis::decode::SubstreamDecoder;
use crate::analysis::test_stream::moving_square_stream;

const W: u32 = 640;
const H: u32 = 360;

/// A textured frame with a bright square at `(x, y)`.
fn frame_with_square(square: Option<(u32, u32, u32)>, base: u8) -> YuvFrame {
    let mut y = vec![0u8; (W * H) as usize];
    for row in 0..H {
        for col in 0..W {
            y[(row * W + col) as usize] = base + (((row / 8 + col / 8) % 2) as u8) * 30;
        }
    }
    if let Some((sx, sy, side)) = square {
        for row in sy..(sy + side).min(H) {
            for col in sx..(sx + side).min(W) {
                y[(row * W + col) as usize] = 250;
            }
        }
    }
    let chroma = ((W / 2) * (H / 2)) as usize;
    YuvFrame::from_planes(
        W,
        H,
        y,
        vec![128; chroma],
        vec![128; chroma],
        Duration::ZERO,
    )
    .unwrap()
}

fn detector() -> MotionRegionDetector {
    MotionRegionDetector::new(MotionRegionConfig::default())
}

/// The regions `d` picks for the motion in `frame` alone.
fn motion_regions(d: &mut MotionRegionDetector, frame: &YuvFrame) -> Vec<PixelRect> {
    let motion = d.detect(frame);
    let targets = RegionTargets {
        motion: &motion,
        ..RegionTargets::default()
    };
    d.regions(&targets, frame.width(), frame.height())
}

#[test]
fn the_first_frame_only_learns() {
    let mut d = detector();
    assert!(
        d.detect(&frame_with_square(Some((100, 100, 40)), 60))
            .is_empty()
    );
}

#[test]
fn a_static_scene_has_no_regions() {
    let mut d = detector();
    for _ in 0..10 {
        assert!(d.detect(&frame_with_square(None, 60)).is_empty());
    }
}

#[test]
fn a_new_object_yields_a_region_covering_it() {
    let mut d = detector();
    d.detect(&frame_with_square(None, 60));
    let regions = motion_regions(&mut d, &frame_with_square(Some((400, 200, 48)), 60));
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

#[test]
fn a_global_brightness_change_relearns_instead_of_reporting() {
    let mut d = detector();
    d.detect(&frame_with_square(None, 60));
    assert!(d.detect(&frame_with_square(None, 140)).is_empty());
    // The new brightness is now the background.
    assert!(d.detect(&frame_with_square(None, 140)).is_empty());
}

#[test]
fn tiny_changes_are_noise() {
    let mut d = detector();
    d.detect(&frame_with_square(None, 60));
    assert!(
        d.detect(&frame_with_square(Some((300, 100, 2)), 60))
            .is_empty()
    );
}

#[test]
fn distant_objects_yield_separate_regions_up_to_the_cap() {
    let config = MotionRegionConfig {
        min_side: 64,
        max_regions: 2,
        ..MotionRegionConfig::default()
    };
    let mut d = MotionRegionDetector::new(config);
    d.detect(&frame_with_square(None, 60));
    let mut y_frame = frame_with_square(Some((16, 16, 32)), 60);
    // Paint two more squares into the frame's luma.
    let mut luma = y_frame.luma().to_vec();
    // The first two are near each other; the third is far from both, so the
    // cap merges the near pair and leaves the far one alone.
    for (sx, sy) in [(112u32, 16u32), (560, 300)] {
        for row in sy..sy + 32 {
            for col in sx..sx + 32 {
                luma[(row * W + col) as usize] = 250;
            }
        }
    }
    let chroma = ((W / 2) * (H / 2)) as usize;
    y_frame = YuvFrame::from_planes(
        W,
        H,
        luma,
        vec![128; chroma],
        vec![128; chroma],
        Duration::ZERO,
    )
    .unwrap();
    let regions = motion_regions(&mut d, &y_frame);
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
    let mut d = detector();
    for (i, au) in stream.iter().enumerate() {
        let frame = decoder.decode(au, Duration::ZERO, true).unwrap().unwrap();
        let regions = motion_regions(&mut d, &frame);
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
