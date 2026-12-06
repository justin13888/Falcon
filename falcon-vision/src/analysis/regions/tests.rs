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
    let regions = d.detect(&frame_with_square(Some((400, 200, 48)), 60));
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
    let regions = d.detect(&y_frame);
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
        let regions = d.detect(&frame);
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
    /// Merged regions stay inside the frame, number at most the cap, and
    /// cover every input box.
    #[test]
    fn merged_regions_are_bounded_and_cover_their_inputs(
        boxes in prop::collection::vec((0u32..600, 0u32..340, 1u32..80, 1u32..80), 0..12),
        min_side in 16u32..400,
        max_regions in 1usize..5,
    ) {
        let boxes: Vec<PixelRect> = boxes
            .into_iter()
            .map(|(x, y, w, h)| PixelRect::new(x, y, w, h).clamp_to(W, H))
            .filter(|b| !b.is_empty())
            .collect();
        let regions = merge_regions(boxes.clone(), min_side, max_regions, W, H);
        prop_assert!(regions.len() <= max_regions);
        for r in &regions {
            prop_assert!(r.right() <= W && r.bottom() <= H, "{:?}", r);
            prop_assert!(r.width >= min_side.min(W) && r.height >= min_side.min(H), "{:?}", r);
        }
        for b in &boxes {
            prop_assert!(regions.iter().any(|r| r.contains(b)), "{:?} uncovered by {:?}", b, regions);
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
