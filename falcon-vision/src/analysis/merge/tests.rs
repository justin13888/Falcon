#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use proptest::prelude::*;

use super::*;

fn det(label: &str, confidence: f32, b: [f32; 4]) -> Detection {
    Detection {
        label: label.into(),
        confidence,
        bbox: BoundingBox {
            xmin: b[0],
            ymin: b[1],
            xmax: b[2],
            ymax: b[3],
        },
    }
}

/// Fold detections from regions of a 320x192 frame.
fn fold(found: Vec<(Detection, PixelRect)>) -> Vec<Detection> {
    merge_across_regions(found, (320, 192))
}

const LEFT: PixelRect = PixelRect {
    x: 0,
    y: 0,
    width: 192,
    height: 192,
};
const RIGHT: PixelRect = PixelRect {
    x: 128,
    y: 0,
    width: 192,
    height: 192,
};

#[test]
fn an_object_in_the_overlap_of_two_tiles_is_one_detection() {
    let merged = fold(vec![
        (det("person", 0.8, [140.0, 80.0, 164.0, 104.0]), LEFT),
        (det("person", 0.9, [140.5, 80.0, 164.0, 104.5]), RIGHT),
    ]);
    assert_eq!(merged.len(), 1, "{merged:?}");
    assert_eq!(merged[0].confidence, 0.9);
    assert_eq!(merged[0].bbox.as_array(), [140.0, 80.0, 164.0, 104.5]);
}

/// The tile that holds only part of the object returns a box cut at its
/// edge, which lies inside the other tile's whole box.
#[test]
fn a_piece_cut_off_by_one_tile_folds_into_the_whole_object() {
    let merged = fold(vec![
        (det("car", 0.9, [100.0, 50.0, 180.0, 90.0]), LEFT),
        (det("car", 0.7, [128.0, 50.0, 180.0, 90.0]), RIGHT),
    ]);
    assert_eq!(merged.len(), 1, "{merged:?}");
    assert_eq!(merged[0].bbox.as_array(), [100.0, 50.0, 180.0, 90.0]);
}

/// Tiles that meet without overlapping cut an object across the seam into
/// two pieces that do not intersect; they abut along the cut.
#[test]
fn pieces_meeting_at_a_seam_are_one_object() {
    let left = PixelRect::new(0, 0, 160, 160);
    let right = PixelRect::new(160, 0, 160, 160);
    let merged = fold(vec![
        (det("person", 0.9, [140.0, 80.0, 160.0, 104.0]), left),
        (det("person", 0.6, [160.0, 81.0, 164.0, 103.0]), right),
    ]);
    assert_eq!(merged.len(), 1, "{merged:?}");
    assert_eq!(merged[0].bbox.as_array(), [140.0, 80.0, 164.0, 104.0]);

    let top = PixelRect::new(0, 0, 160, 100);
    let bottom = PixelRect::new(0, 100, 160, 100);
    let merged = fold(vec![
        (det("dog", 0.9, [20.0, 70.0, 60.0, 100.0]), top),
        (det("dog", 0.9, [22.0, 100.0, 58.0, 130.0]), bottom),
    ]);
    assert_eq!(merged.len(), 1, "{merged:?}");
}

/// Two people side by side, neither cut by a crop edge, stay two.
#[test]
fn neighbours_not_cut_by_a_seam_stay_apart() {
    let left = PixelRect::new(0, 0, 160, 160);
    let right = PixelRect::new(160, 0, 160, 160);
    let merged = fold(vec![
        (det("person", 0.9, [120.0, 80.0, 150.0, 140.0]), left),
        (det("person", 0.9, [165.0, 80.0, 190.0, 140.0]), right),
    ]);
    assert_eq!(merged.len(), 2, "{merged:?}");
}

/// Pieces across a seam that barely share a side are not one object.
#[test]
fn pieces_offset_along_the_seam_stay_apart() {
    let left = PixelRect::new(0, 0, 160, 160);
    let right = PixelRect::new(160, 0, 160, 160);
    let merged = fold(vec![
        (det("person", 0.9, [140.0, 10.0, 160.0, 50.0]), left),
        (det("person", 0.9, [160.0, 45.0, 180.0, 85.0]), right),
    ]);
    assert_eq!(merged.len(), 2, "{merged:?}");
}

/// The detector's own decisions inside one crop are never overridden.
#[test]
fn detections_from_the_same_region_are_never_folded() {
    let merged = fold(vec![
        (det("person", 0.9, [10.0, 10.0, 50.0, 90.0]), LEFT),
        (det("person", 0.8, [15.0, 12.0, 48.0, 88.0]), LEFT),
    ]);
    assert_eq!(merged.len(), 2);
}

#[test]
fn different_labels_are_never_folded() {
    let merged = fold(vec![
        (det("person", 0.9, [140.0, 80.0, 164.0, 104.0]), LEFT),
        (det("bicycle", 0.9, [140.0, 80.0, 164.0, 104.0]), RIGHT),
    ]);
    assert_eq!(merged.len(), 2);
}

/// A box that stops at a region's edge inside the frame may be half an
/// object, so it keeps at most the cap; one that stops short of the edge,
/// or at the frame's own edge, keeps its score, and a weaker score is not
/// raised.
#[test]
fn a_box_cut_off_by_a_region_edge_is_capped() {
    let one = |confidence, b, region| fold(vec![(det("car", confidence, b), region)])[0].confidence;
    // RIGHT spans x 128..320: its left edge is inside the frame.
    assert_eq!(one(0.95, [128.0, 50.0, 180.0, 90.0], RIGHT), CUT_CONFIDENCE);
    assert_eq!(one(0.95, [140.0, 50.0, 180.0, 90.0], RIGHT), 0.95);
    assert_eq!(one(0.95, [260.0, 50.0, 320.0, 192.0], RIGHT), 0.95);
    assert_eq!(one(0.3, [128.0, 50.0, 180.0, 90.0], RIGHT), 0.3);
    let middle = PixelRect::new(100, 60, 100, 100);
    for cut in [
        [100.0, 80.0, 150.0, 120.0],
        [120.0, 60.0, 150.0, 120.0],
        [120.0, 80.0, 200.0, 120.0],
        [120.0, 80.0, 150.0, 160.0],
    ] {
        assert_eq!(one(0.95, cut, middle), CUT_CONFIDENCE, "{cut:?}");
    }
}

/// Regions that between them show every side of an object did not cut it
/// off, whether one saw all of it or each saw a piece.
#[test]
fn a_box_another_region_completes_is_not_capped() {
    let whole = fold(vec![
        (det("car", 0.7, [100.0, 50.0, 180.0, 90.0]), LEFT),
        (det("car", 0.9, [128.0, 50.0, 180.0, 90.0]), RIGHT),
    ]);
    assert_eq!((whole.len(), whole[0].confidence), (1, 0.9));

    let (left, right) = (
        PixelRect::new(0, 0, 160, 192),
        PixelRect::new(160, 0, 160, 192),
    );
    let pieces = fold(vec![
        (det("car", 0.9, [100.0, 50.0, 160.0, 90.0]), left),
        (det("car", 0.8, [160.0, 50.0, 220.0, 90.0]), right),
    ]);
    assert_eq!((pieces.len(), pieces[0].confidence), (1, 0.9));
}

proptest! {
    /// However many overlapping regions see an object whole, it is one
    /// detection, and the result covers every copy.
    #[test]
    fn copies_of_one_object_fold_to_one(
        x in 0.0f32..200.0,
        y in 0.0f32..100.0,
        // Any smaller, and copies jittered apart both ways share less than
        // `CONTAINED` of their area.
        w in 7.0f32..80.0,
        h in 7.0f32..80.0,
        jitter in proptest::collection::vec((0.0f32..1.5, 0.0f32..1.5, 0.1f32..1.0), 1..6),
    ) {
        let found: Vec<_> = jitter
            .iter()
            .enumerate()
            .map(|(i, (dx, dy, c))| {
                (
                    det("person", *c, [x + dx, y + dy, x + w + dx, y + h + dy]),
                    PixelRect::new(i as u32 * 8, 0, 320, 192),
                )
            })
            .collect();
        let merged = fold(found.clone());
        prop_assert_eq!(merged.len(), 1);
        let m = merged[0].bbox;
        for (d, _) in &found {
            prop_assert!(m.xmin <= d.bbox.xmin && m.ymin <= d.bbox.ymin);
            prop_assert!(m.xmax >= d.bbox.xmax && m.ymax >= d.bbox.ymax);
        }
    }

    /// Objects far enough apart never fold, whatever regions saw them.
    #[test]
    fn separate_objects_stay_separate(
        n in 1usize..6,
        w in 4.0f32..30.0,
        same_region in any::<bool>(),
    ) {
        let found: Vec<_> = (0..n)
            .map(|i| {
                let x = i as f32 * 50.0 + 5.0;
                let region = if same_region {
                    LEFT
                } else {
                    PixelRect::new(i as u32, 0, 320, 192)
                };
                (det("person", 0.9, [x, 20.0, x + w, 60.0]), region)
            })
            .collect();
        prop_assert_eq!(fold(found).len(), n);
    }
}
