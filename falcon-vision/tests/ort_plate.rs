//! Model-gated integration tests for the licence plate reader (adr/0080).
//!
//! Ignored by default: they need the two pinned models and a working ONNX
//! Runtime, neither of which lives in the repository. They never download
//! anything; fetch the models first and point the variables at them:
//!
//! ```sh
//! falcon models fetch --dir target/models --model plate-detector --model plate-reader
//! FALCON_TEST_PLATE_DETECTOR_MODEL=$PWD/target/models/plate-detector.onnx \
//! FALCON_TEST_PLATE_READER_MODEL=$PWD/target/models/plate-reader.onnx \
//!   cargo test -p falcon-vision --test ort_plate -- --ignored
//! ```
//!
//! How often real plates are read right is what the `plate_reading` example
//! measures. Here the plate is drawn, so no photo has to be kept.

#![allow(clippy::expect_used, clippy::print_stderr)]

use falcon_vision::{BoundingBox, ModelHandle, ModelStore, OrtPlateReader, PlateReader};
use image::{Rgb, RgbImage};

/// The two models, detector first, or `None` to skip.
async fn models() -> Option<(ModelHandle, ModelHandle)> {
    let (Ok(detector), Ok(reader)) = (
        std::env::var("FALCON_TEST_PLATE_DETECTOR_MODEL"),
        std::env::var("FALCON_TEST_PLATE_READER_MODEL"),
    ) else {
        eprintln!("FALCON_TEST_PLATE_DETECTOR_MODEL or _READER_MODEL unset; skipping");
        return None;
    };
    let detector = ModelStore::ensure(&detector, None)
        .await
        .expect("the detector resolves");
    let reader = ModelStore::ensure(&reader, None)
        .await
        .expect("the reader resolves");
    Some((detector, reader))
}

const TEXT: &str = "TB12CDE";
/// [`TEXT`] in a 5x7 font, a row of pixels per byte.
const GLYPHS: [[u8; 7]; 7] = [
    [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
    [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
    [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
    [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
];

fn fill(image: &mut RgbImage, [x, y, width, height]: [u32; 4], colour: [u8; 3]) {
    for y in y..y + height {
        for x in x..x + width {
            image.put_pixel(x, y, Rgb(colour));
        }
    }
}

/// The back of a car wider than high, so that it is letterboxed, with a
/// plate off its centre, and where that plate is.
fn vehicle() -> (RgbImage, BoundingBox) {
    const DOT: u32 = 3;
    let mut image = RgbImage::from_pixel(480, 320, Rgb([120, 125, 130]));
    fill(&mut image, [30, 40, 420, 240], [150, 25, 30]);
    fill(&mut image, [90, 55, 300, 80], [35, 40, 50]);
    fill(&mut image, [40, 150, 50, 35], [225, 60, 50]);
    fill(&mut image, [390, 150, 50, 35], [225, 60, 50]);
    fill(&mut image, [30, 250, 420, 30], [40, 40, 42]);
    let [x, y, width, height] = [200, 195, 7 * 6 * DOT + 13, 7 * DOT + 12];
    fill(
        &mut image,
        [x - 2, y - 2, width + 4, height + 4],
        [20, 20, 20],
    );
    fill(&mut image, [x, y, width, height], [240, 240, 235]);
    for (at, glyph) in (0u32..).zip(GLYPHS) {
        for (row, bits) in (0u32..).zip(glyph) {
            for column in (0..5).filter(|column| bits & (0x10 >> column) != 0) {
                let left = x + 8 + (at * 6 + column) * DOT;
                fill(
                    &mut image,
                    [left, y + 6 + row * DOT, DOT, DOT],
                    [15, 15, 20],
                );
            }
        }
    }
    let plate = BoundingBox {
        xmin: x as f32,
        ymin: y as f32,
        xmax: (x + width) as f32,
        ymax: (y + height) as f32,
    };
    (image, plate)
}

/// The whole of a look: found in the letterboxed crop, put back into the
/// crop's own pixels, cut out and read.
#[tokio::test]
#[ignore = "needs FALCON_TEST_PLATE_DETECTOR_MODEL, FALCON_TEST_PLATE_READER_MODEL and an ONNX Runtime"]
async fn a_plate_is_found_where_it_is_and_read() {
    let Some((detector, reader)) = models().await else {
        return;
    };
    let plates = OrtPlateReader::load(&detector, &reader).expect("the pinned models load");
    let (image, drawn) = vehicle();
    let read = plates
        .read_plate(image)
        .await
        .expect("inference and decode succeed")
        .expect("the plate is read");
    assert_eq!(read.text, TEXT, "{read:?}");
    assert!((0.0..=1.0).contains(&read.confidence), "{read:?}");
    for (found, expected) in [
        (read.bbox.xmin, drawn.xmin),
        (read.bbox.ymin, drawn.ymin),
        (read.bbox.xmax, drawn.xmax),
        (read.bbox.ymax, drawn.ymax),
    ] {
        assert!((found - expected).abs() <= 12.0, "{read:?} for {drawn:?}");
    }

    let blank = RgbImage::from_pixel(480, 320, Rgb([120, 125, 130]));
    let read = plates.read_plate(blank).await.expect("inference succeeds");
    assert!(read.is_none(), "no plate in a blank crop: {read:?}");
}

/// A model in the other's place is refused when it is loaded, by name, and
/// not at the first vehicle.
#[tokio::test]
#[ignore = "needs FALCON_TEST_PLATE_DETECTOR_MODEL, FALCON_TEST_PLATE_READER_MODEL and an ONNX Runtime"]
async fn a_model_of_another_shape_is_refused() {
    let Some((detector, reader)) = models().await else {
        return;
    };
    for (first, second, refused) in [
        (&reader, &reader, "plate detector"),
        (&detector, &detector, "plate reader"),
    ] {
        let error = OrtPlateReader::load(first, second)
            .expect_err("the shape is wrong")
            .to_string();
        assert!(error.contains(refused), "{error}");
    }
}
