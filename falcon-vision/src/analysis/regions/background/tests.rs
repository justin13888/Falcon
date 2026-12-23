#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use super::*;

fn frame(width: u32, height: u32) -> YuvFrame {
    YuvFrame::solid(width, height, 90, Duration::ZERO)
}

/// The height lands near the target for the sizes cameras send, and a frame
/// already smaller is left as it is.
#[test]
fn planes_are_about_the_target_height() {
    for (width, height, expected) in [
        (640, 360, (160, 90, 4)),
        (704, 480, (141, 96, 5)),
        (1920, 1080, (175, 99, 11)),
        (160, 90, (160, 90, 1)),
        (1, 1, (1, 1, 1)),
    ] {
        let plane = Plane::of(&frame(width, height), 100);
        assert_eq!((plane.width, plane.height, plane.step), expected);
        assert_eq!(plane.pixels.len(), (plane.width * plane.height) as usize);
        assert!(plane.pixels.iter().all(|p| (p - 90.0).abs() < 1e-3));
    }
}

/// Blocks cut short by the right and bottom edges average what they have.
#[test]
fn edge_blocks_average_their_own_pixels() {
    let plane = [
        0u8, 10, 100, //
        20, 30, 200, //
        40, 60, 7,
    ];
    let means = box_average(&plane, 3, 2, |v| f32::from(*v));
    assert_eq!(means, vec![15.0, 150.0, 50.0, 7.0]);
}

/// The levels ignore the few darkest and brightest pixels.
#[test]
fn levels_skip_the_extremes() {
    let pixels = (0..100).map(|i| match i {
        0..3 => 0.0,
        3..50 => 40.0,
        50..98 => 120.0,
        _ => 255.0,
    });
    assert_eq!(
        Levels::of(pixels),
        Levels {
            low: 40.0,
            high: 120.0
        }
    );
}

/// Whatever the levels, normalising never lowers the threshold, and at full
/// contrast it is raised by the documented factor.
#[test]
fn the_limit_runs_from_the_threshold_to_the_full_contrast_factor() {
    for (low, high, limit) in [
        (100.0, 100.0, 12.0),
        (20.0, 60.0, 12.0),
        (0.0, 127.5, 12.0),
        (0.0, 255.0, 24.0),
    ] {
        let window = ContrastWindow::normalised(12.0, Levels { low, high });
        assert!((window.limit - limit).abs() < 1e-3, "{low}..{high}");
    }
}
