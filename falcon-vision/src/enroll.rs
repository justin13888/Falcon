//! Turning an uploaded photo into the embedding a person is matched by
//! (adr/0073).

use std::io::Cursor;
use std::sync::Arc;

use bytes::Bytes;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder as _, ImageError, ImageReader, Limits};
use tokio::sync::Semaphore;

use crate::error::CvError;
use crate::face::{FaceDetector, FaceEmbedder, FaceEmbedding};
use crate::face_align::align_face;

/// Longest side of a photo that is decoded: a 50-megapixel phone camera's
/// is 8160.
const MAX_PHOTO_SIDE: u32 = 10_000;

/// Most memory a photo may decode to. A 50-megapixel one takes 150 MB.
const MAX_DECODED_BYTES: u64 = 192 * 1024 * 1024;

/// Photos are shrunk to this longest side before anything looks at them. The
/// detector sees at most 640 pixels a side and the embedder 112.
const WORKING_SIDE: u32 = 2048;

/// Why a photo cannot enroll a face. All but [`EnrollError::Model`] are about
/// the photo, and their messages are for whoever chose it.
#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    #[error("not a readable JPEG or PNG image")]
    Undecodable,
    #[error("the image is too large; use one of at most 50 megapixels")]
    TooLarge,
    #[error("no face was found")]
    NoFace,
    #[error("{0} faces were found; crop the photo to the one to enroll")]
    ManyFaces(usize),
    #[error("the face's eyes, nose and mouth could not be located")]
    Unaligned,
    /// The models failed; nothing is wrong with the photo.
    #[error("the face models failed: {0}")]
    Model(#[from] CvError),
}

/// Embeds the one face in a photo with the models live matching runs on.
pub struct FaceEnroller {
    detector: Arc<dyn FaceDetector>,
    embedder: Arc<dyn FaceEmbedder>,
    /// Photos are taken one at a time: a decoded one can be 150 MB.
    turn: Semaphore,
}

impl std::fmt::Debug for FaceEnroller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaceEnroller")
            .field("detector", &self.detector.name())
            .field("embedder", &self.embedder.name())
            .finish_non_exhaustive()
    }
}

impl FaceEnroller {
    #[must_use]
    pub fn new(detector: Arc<dyn FaceDetector>, embedder: Arc<dyn FaceEmbedder>) -> Self {
        Self {
            detector,
            embedder,
            turn: Semaphore::new(1),
        }
    }

    /// The embedding of the only face in `photo`, a JPEG or PNG file.
    ///
    /// # Errors
    ///
    /// When the photo cannot be decoded, shows no face or several, or its
    /// face cannot be aligned; [`EnrollError::Model`] when a model fails.
    pub async fn embed_photo(&self, photo: Bytes) -> Result<FaceEmbedding, EnrollError> {
        // The semaphore is never closed.
        let _turn = self.turn.acquire().await.ok();
        let image = tokio::task::spawn_blocking(move || decode(photo))
            .await
            .map_err(|e| CvError::Scheduler(format!("photo decode task failed: {e}")))??;
        let faces = self.detector.detect_faces(image.clone()).await?;
        let face = match faces.as_slice() {
            [] => return Err(EnrollError::NoFace),
            [face] => face,
            several => return Err(EnrollError::ManyFaces(several.len())),
        };
        let aligned = face
            .landmarks
            .and_then(|landmarks| align_face(&image, &landmarks))
            .ok_or(EnrollError::Unaligned)?;
        let embedding = self.embedder.embed(aligned).await?;
        // Stored, either of these would silently never match.
        if embedding.iter().any(|v| !v.is_finite()) || embedding.iter().all(|v| *v == 0.0) {
            return Err(CvError::Scheduler("the embedder returned no direction".into()).into());
        }
        Ok(embedding)
    }
}

/// Decode a photo upright, at most [`WORKING_SIDE`] a side.
fn decode(photo: Bytes) -> Result<DynamicImage, EnrollError> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_PHOTO_SIDE);
    limits.max_image_height = Some(MAX_PHOTO_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    let mut reader = ImageReader::new(Cursor::new(photo))
        .with_guessed_format()
        .map_err(|_| EnrollError::Undecodable)?;
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(refusal)?;
    limits.reserve(decoder.total_bytes()).map_err(refusal)?;
    // Phones store portraits sideways and say so in Exif; a sideways face is
    // not detected.
    let orientation = decoder.orientation().map_err(refusal)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(refusal)?;
    if image.width().max(image.height()) > WORKING_SIDE {
        image = image.resize(WORKING_SIDE, WORKING_SIDE, FilterType::Triangle);
    }
    image.apply_orientation(orientation);
    Ok(DynamicImage::ImageRgb8(image.into_rgb8()))
}

fn refusal(error: ImageError) -> EnrollError {
    match error {
        ImageError::Limits(_) => EnrollError::TooLarge,
        _ => EnrollError::Undecodable,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use image::{ImageFormat, Rgb, RgbImage};

    use super::*;
    use crate::detector::BoundingBox;
    use crate::face::{FaceDetection, StubFaceDetector, StubFaceEmbedder};

    const LANDMARKS: [[f32; 2]; 5] = [
        [40.0, 50.0],
        [72.0, 50.0],
        [56.0, 70.0],
        [42.0, 92.0],
        [70.0, 92.0],
    ];

    fn face(landmarks: Option<[[f32; 2]; 5]>) -> FaceDetection {
        FaceDetection {
            bbox: BoundingBox {
                xmin: 20.0,
                ymin: 20.0,
                xmax: 90.0,
                ymax: 110.0,
            },
            confidence: 0.9,
            landmarks,
        }
    }

    fn encode(image: &RgbImage, format: ImageFormat) -> Bytes {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).unwrap();
        out.into_inner().into()
    }

    fn photo() -> Bytes {
        encode(&RgbImage::new(120, 120), ImageFormat::Png)
    }

    fn enroller(faces: Vec<FaceDetection>) -> FaceEnroller {
        FaceEnroller::new(
            Arc::new(StubFaceDetector { faces }),
            Arc::new(StubFaceEmbedder::one_hot(4, 1)),
        )
    }

    /// Keeps the image it was given.
    #[derive(Default)]
    struct Spy(Mutex<Option<DynamicImage>>);

    #[async_trait]
    impl FaceDetector for Spy {
        async fn detect_faces(&self, image: DynamicImage) -> Result<Vec<FaceDetection>, CvError> {
            *self.0.lock().unwrap() = Some(image);
            Ok(vec![face(Some(LANDMARKS))])
        }
        fn name(&self) -> &'static str {
            "spy"
        }
    }

    #[async_trait]
    impl FaceEmbedder for Spy {
        async fn embed(&self, crop: DynamicImage) -> Result<FaceEmbedding, CvError> {
            *self.0.lock().unwrap() = Some(crop);
            Ok(vec![1.0])
        }
        fn dimension(&self) -> usize {
            1
        }
        fn name(&self) -> &'static str {
            "spy"
        }
    }

    #[tokio::test]
    async fn a_photo_of_one_face_is_embedded() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg] {
            let photo = encode(&RgbImage::new(120, 120), format);
            let embedding = enroller(vec![face(Some(LANDMARKS))])
                .embed_photo(photo)
                .await
                .unwrap();
            assert_eq!(embedding, vec![0.0, 1.0, 0.0, 0.0]);
        }
    }

    #[tokio::test]
    async fn no_face_and_several_are_refused() {
        let err = enroller(vec![]).embed_photo(photo()).await.unwrap_err();
        assert!(matches!(err, EnrollError::NoFace));
        let two = vec![face(Some(LANDMARKS)); 2];
        let err = enroller(two).embed_photo(photo()).await.unwrap_err();
        assert!(matches!(err, EnrollError::ManyFaces(2)));
    }

    /// An unaligned embedding is never made, so it is never stored.
    #[tokio::test]
    async fn a_face_that_cannot_be_aligned_is_refused() {
        for landmarks in [None, Some([[50.0, 50.0]; 5])] {
            let err = enroller(vec![face(landmarks)])
                .embed_photo(photo())
                .await
                .unwrap_err();
            assert!(matches!(err, EnrollError::Unaligned));
        }
    }

    #[tokio::test]
    async fn the_embedder_is_given_the_aligned_crop() {
        let image = RgbImage::from_fn(300, 200, |x, y| Rgb([x as u8, y as u8, 90]));
        let embedder = Arc::new(Spy::default());
        let enroller = FaceEnroller::new(
            Arc::new(StubFaceDetector {
                faces: vec![face(Some(LANDMARKS))],
            }),
            embedder.clone(),
        );
        enroller
            .embed_photo(encode(&image, ImageFormat::Png))
            .await
            .unwrap();
        let given = embedder.0.lock().unwrap().take().unwrap();
        let aligned = align_face(&DynamicImage::ImageRgb8(image), &LANDMARKS).unwrap();
        assert_eq!(given, aligned);
    }

    #[tokio::test]
    async fn an_embedding_without_a_direction_is_a_model_failure() {
        for bad in [vec![0.0; 4], vec![f32::NAN, 1.0]] {
            let enroller = FaceEnroller::new(
                Arc::new(StubFaceDetector {
                    faces: vec![face(Some(LANDMARKS))],
                }),
                Arc::new(StubFaceEmbedder { embedding: bad }),
            );
            let err = enroller.embed_photo(photo()).await.unwrap_err();
            assert!(matches!(err, EnrollError::Model(_)));
        }
    }

    #[tokio::test]
    async fn what_is_not_a_photo_is_refused() {
        let whole = photo();
        for bytes in [
            Bytes::new(),
            Bytes::from_static(b"GIF89a not a photo"),
            whole.slice(..whole.len() / 2),
        ] {
            let err = enroller(vec![]).embed_photo(bytes).await.unwrap_err();
            assert!(matches!(err, EnrollError::Undecodable), "{err}");
        }
    }

    /// A PNG of a few bytes can claim any size; it is refused from its
    /// header, before its pixels are allocated.
    #[test]
    fn an_image_that_decodes_to_too_much_is_refused() {
        // Under the side limit, over the memory one, and the reverse.
        for (width, height) in [(9_999u32, 9_999u32), (10_001, 1)] {
            let mut png = encode(&RgbImage::new(1, 1), ImageFormat::Png).to_vec();
            png[16..20].copy_from_slice(&width.to_be_bytes());
            png[20..24].copy_from_slice(&height.to_be_bytes());
            let crc = crc32(&png[12..29]);
            png[29..33].copy_from_slice(&crc.to_be_bytes());
            let err = decode(png.into()).unwrap_err();
            assert!(matches!(err, EnrollError::TooLarge), "{err}");
        }
    }

    /// PNG's checksum, bit by bit.
    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |c, _| {
                (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
            })
        })
    }

    /// A phone's portrait, stored sideways with Exif orientation 6, reaches
    /// the detector upright and shrunk to the working size.
    #[tokio::test]
    async fn a_sideways_phone_photo_is_turned_upright() {
        // Stored 2400x1200, left half red. Turned a quarter clockwise, the
        // red half is on top.
        let stored = RgbImage::from_fn(2400, 1200, |x, _| {
            Rgb(if x < 1200 { [250, 0, 0] } else { [0, 0, 250] })
        });
        let jpeg = encode(&stored, ImageFormat::Jpeg);
        // An APP1 segment: "Exif", a big-endian TIFF header and one entry,
        // 0x0112 (orientation), SHORT, count 1, value 6.
        let mut exif = b"\xFF\xE1\x00\x22Exif\0\0MM\0\x2A\0\0\0\x08\0\x01".to_vec();
        exif.extend(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
        let photo = [&jpeg[..2], &exif, &jpeg[2..]].concat();

        let detector = Arc::new(Spy::default());
        let enroller = FaceEnroller::new(detector.clone(), Arc::new(Spy::default()));
        enroller.embed_photo(photo.into()).await.unwrap();
        let seen = detector.0.lock().unwrap().take().unwrap().to_rgb8();
        assert_eq!(seen.dimensions(), (1024, 2048));
        assert!(seen.get_pixel(500, 100).0[0] > 200);
        assert!(seen.get_pixel(500, 1900).0[2] > 200);
    }
}
