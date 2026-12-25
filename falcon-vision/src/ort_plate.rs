//! Licence plates by two small ONNX models (adr/0080): one finds the plate on
//! a vehicle's crop, the other reads it.
//!
//! The detector is a YOLOv9 with its own NMS:
//!
//! Input:  `(1, 3, S, S)` f32 RGB CHW in `[0, 1]`, letterboxed to the square
//!         `S` its graph fixes (256 for the pinned one)
//! Output: `(N, 7)` f32 rows `image, x0, y0, x1, y1, class, score`, boxes in
//!         network pixels
//!
//! The reader is a compact convolutional transformer with a fixed number of
//! character slots, each its own classifier, so it knows no grammar and reads
//! one line:
//!
//! Input:  `(1, 64, 128, 3)` u8 RGB HWC, the plate stretched to fill it
//! Output: `plate`, `(1, slots, 37)` f32 probabilities over [`ALPHABET`]

use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::ExecutionProvider;
use image::{DynamicImage, RgbImage};
use ndarray::Array4;
use ort::session::Session;
use ort::value::{TensorRef, ValueType};
use parking_lot::Mutex;

use crate::analysis::{PlateRead, PlateReader};
use crate::detector::BoundingBox;
use crate::error::CvError;
use crate::image_ops::{letterbox, rgb_to_tensor, unletterbox_bbox};
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};

/// What the reader's classes mean. The last marks a slot with no character.
const ALPHABET: &[u8; 37] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_";
const EMPTY: u8 = b'_';
const READER_WIDTH: u32 = 128;
const READER_HEIGHT: u32 = 64;
const READER_OUTPUT: &str = "plate";
/// Columns of a detector row.
const DETECTION_COLUMNS: usize = 7;
/// Least score of a plate worth reading.
const MIN_SCORE: f32 = 0.4;
/// Least width of a plate as a multiple of its height. One squarer than this
/// has two lines, which the reader would run together or drop half of.
const MIN_ASPECT: f32 = 1.4;
/// Fewest characters taken for a plate. What is shorter is mostly part of
/// one, or a sign.
const MIN_CHARACTERS: usize = 4;

/// The two models, each on one CPU thread.
pub struct OrtPlateReader {
    models: Arc<Mutex<Models>>,
}

struct Models {
    detector: Session,
    /// Side of the detector's square input.
    side: u32,
    reader: Session,
}

impl std::fmt::Debug for OrtPlateReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtPlateReader").finish_non_exhaustive()
    }
}

impl OrtPlateReader {
    /// Load both models on the CPU provider with one thread each, whatever
    /// the object detector runs on: the time a look takes is then what it
    /// costs, which is what paces plate reading.
    ///
    /// # Errors
    ///
    /// [`CvError::Scheduler`] when a model does not have the shape described
    /// above, and any ONNX Runtime error building a session.
    pub fn load(detector: &ModelHandle, reader: &ModelHandle) -> Result<Self, CvError> {
        let tuning = SessionTuning {
            provider: ExecutionProvider::Cpu,
            intra_threads: 1,
            ..SessionTuning::default()
        };
        let (detector_session, _) = tuned_session(&detector.path, &tuning)?;
        let (reader_session, _) = tuned_session(&reader.path, &tuning)?;
        let side = match input_shape(&detector_session).as_deref() {
            Some([1, 3, height, width]) if height == width => u32::try_from(*width).ok(),
            _ => None,
        }
        .filter(|side| *side > 0)
        .ok_or_else(|| {
            CvError::Scheduler(format!(
                "plate detector {}: expected one image input of a fixed square size, (1, 3, S, S)",
                detector.path.display()
            ))
        })?;
        let reads_text = reader_session
            .outputs()
            .iter()
            .any(|o| o.name() == READER_OUTPUT);
        let (height, width) = (i64::from(READER_HEIGHT), i64::from(READER_WIDTH));
        if !reads_text
            || !matches!(input_shape(&reader_session).as_deref(),
                Some([_, h, w, 3]) if (*h, *w) == (height, width))
        {
            return Err(CvError::Scheduler(format!(
                "plate reader {}: expected a (1, {height}, {width}, 3) input and a \
                 `{READER_OUTPUT}` output",
                reader.path.display()
            )));
        }
        Ok(Self {
            models: Arc::new(Mutex::new(Models {
                detector: detector_session,
                side,
                reader: reader_session,
            })),
        })
    }
}

/// The dimensions of a model's first input; a dynamic one is negative.
fn input_shape(session: &Session) -> Option<Vec<i64>> {
    match session.inputs().first()?.dtype() {
        ValueType::Tensor { shape, .. } => Some(shape.to_vec()),
        _ => None,
    }
}

#[async_trait]
impl PlateReader for OrtPlateReader {
    async fn read_plate(&self, vehicle: RgbImage) -> Result<Option<PlateRead>, CvError> {
        let models = self.models.clone();
        // Inference is CPU-blocking; offload it, as the other detectors do.
        tokio::task::spawn_blocking(move || models.lock().read(vehicle))
            .await
            .map_err(|e| CvError::Scheduler(format!("plate reading task: {e}")))?
    }

    fn name(&self) -> &'static str {
        "ort-plate"
    }
}

impl Models {
    fn read(&mut self, vehicle: RgbImage) -> Result<Option<PlateRead>, CvError> {
        let vehicle = DynamicImage::ImageRgb8(vehicle);
        let (boxed, scale, pad_x, pad_y) = letterbox(&vehicle, self.side);
        let input = rgb_to_tensor(&boxed, self.side)?;
        let found = {
            let outputs = self
                .detector
                .run(ort::inputs![TensorRef::from_array_view(input.view())?])?;
            let Some((_, rows)) = outputs.iter().next() else {
                return Ok(None);
            };
            best_plate(rows.try_extract_tensor::<f32>()?.1)
        };
        let Some(found) = found else {
            return Ok(None);
        };
        let (width, height) = (vehicle.width(), vehicle.height());
        let [xmin, ymin, xmax, ymax] = unletterbox_bbox(found, scale, pad_x, pad_y, width, height);
        let bbox = BoundingBox {
            xmin,
            ymin,
            xmax,
            ymax,
        };
        if !is_one_line(&bbox) {
            return Ok(None);
        }
        let plate = vehicle.crop_imm(
            xmin as u32,
            ymin as u32,
            ((xmax - xmin) as u32).max(1),
            ((ymax - ymin) as u32).max(1),
        );
        let outputs = {
            let input = reader_input(&plate)?;
            self.reader
                .run(ort::inputs![TensorRef::from_array_view(input.view())?])?
        };
        let Some(slots) = outputs.get(READER_OUTPUT) else {
            return Ok(None);
        };
        let text = decode_text(slots.try_extract_tensor::<f32>()?.1);
        Ok(text.map(|(text, confidence)| PlateRead {
            bbox,
            text,
            confidence,
        }))
    }
}

/// The box of the highest-scoring detector row that reaches [`MIN_SCORE`].
fn best_plate(rows: &[f32]) -> Option<[f32; 4]> {
    rows.chunks_exact(DETECTION_COLUMNS)
        .filter_map(|row| match row {
            [_, x0, y0, x1, y1, _, score] if *score >= MIN_SCORE => {
                Some(([*x0, *y0, *x1, *y1], *score))
            }
            _ => None,
        })
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(bbox, _)| bbox)
}

/// Whether a plate this shape has one line. Written to refuse NaN too.
fn is_one_line(bbox: &BoundingBox) -> bool {
    let (width, height) = (bbox.xmax - bbox.xmin, bbox.ymax - bbox.ymin);
    height >= 1.0 && width >= height * MIN_ASPECT
}

fn reader_input(plate: &DynamicImage) -> Result<Array4<u8>, CvError> {
    let resized = plate
        .resize_exact(
            READER_WIDTH,
            READER_HEIGHT,
            image::imageops::FilterType::Triangle,
        )
        .into_rgb8();
    Array4::from_shape_vec(
        (1, READER_HEIGHT as usize, READER_WIDTH as usize, 3),
        resized.into_raw(),
    )
    .map_err(|e| CvError::Scheduler(format!("plate reader input: {e}")))
}

/// The text the reader's slots spell, and the probability of its least
/// certain character. `None` when it is too short for a plate, or has a gap:
/// a slot the reader could not fill is a character missed.
fn decode_text(slots: &[f32]) -> Option<(String, f32)> {
    let mut read: Vec<(u8, f32)> = slots
        .chunks_exact(ALPHABET.len())
        .filter_map(|slot| {
            ALPHABET
                .iter()
                .copied()
                .zip(slot.iter().copied())
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
        })
        .collect();
    while read.last().is_some_and(|(c, _)| *c == EMPTY) {
        read.pop();
    }
    if read.len() < MIN_CHARACTERS || read.iter().any(|(c, _)| *c == EMPTY) {
        return None;
    }
    let confidence = read.iter().map(|(_, p)| *p).fold(1.0, f32::min);
    Some((
        read.iter().map(|(c, _)| char::from(*c)).collect(),
        confidence,
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The slots of a reader that says `text`, each character with `sure`.
    fn slots(text: &str, sure: &[f32]) -> Vec<f32> {
        text.bytes()
            .zip(sure)
            .flat_map(|(c, p)| {
                let at = ALPHABET.iter().position(|a| *a == c).unwrap();
                let rest = (1.0 - p) / (ALPHABET.len() - 1) as f32;
                (0..ALPHABET.len()).map(move |i| if i == at { *p } else { rest })
            })
            .collect()
    }

    proptest! {
        /// What the slots spell is read back without its padding, as sure as
        /// its least sure character; padding counts for nothing.
        #[test]
        fn slots_spell_the_plate(
            text in "[0-9A-Z]{4,10}",
            sure in prop::collection::vec(0.5f32..1.0, 10),
        ) {
            let padded = format!("{text:_<10}");
            let least = sure[..text.len()].iter().copied().fold(1.0, f32::min);
            prop_assert_eq!(decode_text(&slots(&padded, &sure)), Some((text, least)));
        }
    }

    #[test]
    fn a_gap_or_too_few_characters_is_no_plate() {
        for text in ["AB_2CDE___", "_AB12CDE__", "AB1_______", "__________"] {
            assert_eq!(decode_text(&slots(text, &[0.9; 10])), None, "{text}");
        }
        assert_eq!(decode_text(&[]), None);
    }

    #[test]
    fn the_best_box_above_the_score_is_read() {
        let row = |x0: f32, score: f32| [0.0, x0, 2.0, 50.0, 12.0, 0.0, score];
        let rows = |all: &[[f32; 7]]| best_plate(&all.concat());
        assert_eq!(rows(&[]), None);
        assert_eq!(rows(&[row(1.0, 0.39), row(2.0, f32::NAN)]), None);
        assert_eq!(
            rows(&[row(1.0, 0.5), row(2.0, 0.8), row(3.0, 0.7)]),
            Some([2.0, 2.0, 50.0, 12.0])
        );
    }

    /// A European plate is about 4.7 times as wide as high and a US one 2;
    /// a motorcycle's two lines come near a square.
    #[test]
    fn square_plates_are_refused() {
        let plate = |width: f32, height: f32| BoundingBox {
            xmin: 10.0,
            ymin: 10.0,
            xmax: 10.0 + width,
            ymax: 10.0 + height,
        };
        assert!(is_one_line(&plate(94.0, 20.0)));
        assert!(is_one_line(&plate(60.0, 30.0)));
        assert!(!is_one_line(&plate(36.0, 30.0)));
        assert!(!is_one_line(&plate(5.0, 0.0)));
        assert!(!is_one_line(&plate(f32::NAN, 30.0)));
    }

    /// The reader is handed the plate as bytes, row by row, RGB.
    #[test]
    fn the_reader_sees_the_whole_plate_in_rgb() {
        let plate = RgbImage::from_fn(256, 32, |x, _| {
            image::Rgb(if x < 128 {
                [200, 10, 20]
            } else {
                [30, 40, 250]
            })
        });
        let input = reader_input(&DynamicImage::ImageRgb8(plate)).unwrap();
        assert_eq!(input.shape(), [1, 64, 128, 3]);
        for (x, colour) in [(0, [200, 10, 20]), (127, [30, 40, 250])] {
            for y in [0, 63] {
                let seen: Vec<u8> = (0..3).map(|c| input[[0, y, x, c]]).collect();
                assert_eq!(seen, colour);
            }
        }
    }
}
