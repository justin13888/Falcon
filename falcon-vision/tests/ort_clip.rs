//! Model-gated integration tests for CLIP (adr/0081): Falcon's embeddings
//! against the reference in `fixtures/clip_reference.json`, which
//! `fixtures/clip_reference.py` made with OpenAI's own weights.
//!
//! Ignored by default: they need the three pinned files and a working ONNX
//! Runtime, neither of which lives in the repository. They never download
//! anything; fetch the files first and name their directory:
//!
//! ```sh
//! falcon models fetch --dir target/models \
//!   --model clip-image --model clip-text --model clip-vocabulary
//! FALCON_TEST_CLIP_DIR=$PWD/target/models \
//!   cargo test -p falcon-vision --test ort_clip -- --ignored
//! ```

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::print_stderr)]

use std::io::Cursor;
use std::path::PathBuf;

use bytes::Bytes;
use falcon_vision::{ClipEmbedder as _, CvError, ModelHandle, ModelStore, OrtClip};
use image::{ImageFormat, Rgb, RgbImage};
use serde_json::Value;

/// Least cosine similarity to the reference. PyTorch and ONNX Runtime, and
/// the two bicubic filters, round differently.
const ALIKE: f32 = 0.999;

/// The image model, the text model and the vocabulary, or `None` to skip.
async fn files() -> Option<[ModelHandle; 3]> {
    let Ok(dir) = std::env::var("FALCON_TEST_CLIP_DIR") else {
        eprintln!("FALCON_TEST_CLIP_DIR unset; skipping");
        return None;
    };
    let dir = PathBuf::from(dir);
    let open = async |file: &str| ModelStore::ensure(dir.join(file), None).await.unwrap();
    Some([
        open("clip-image.onnx").await,
        open("clip-text.onnx").await,
        open("clip-vocabulary.txt").await,
    ])
}

fn floats(value: &Value) -> Vec<f32> {
    let numbers = value.as_array().unwrap().iter();
    numbers.map(|n| n.as_f64().unwrap() as f32).collect()
}

fn alike(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

fn numbers<const N: usize>(value: &Value) -> [u32; N] {
    std::array::from_fn(|i| u32::try_from(value[i].as_u64().unwrap()).unwrap())
}

fn colour(value: &Value) -> Rgb<u8> {
    Rgb(numbers::<3>(value).map(|c| u8::try_from(c).unwrap()))
}

/// The picture the reference describes, as a PNG so that nothing is lost.
fn drawn(spec: &Value) -> Bytes {
    let [width, height] = numbers(&spec["size"]);
    let mut image = RgbImage::from_pixel(width, height, colour(&spec["background"]));
    for rectangle in spec["rectangles"].as_array().unwrap() {
        let [x, y, w, h] = numbers(&rectangle[0]);
        for (px, py) in (y..y + h).flat_map(|py| (x..x + w).map(move |px| (px, py))) {
            image.put_pixel(px, py, colour(&rectangle[1]));
        }
    }
    let mut file = Cursor::new(Vec::new());
    image.write_to(&mut file, ImageFormat::Png).unwrap();
    file.into_inner().into()
}

/// Pictures and texts come out where OpenAI's own weights put them, so each
/// is nearest to what the reference says it is nearest to.
#[tokio::test]
#[ignore = "needs FALCON_TEST_CLIP_DIR and an ONNX Runtime"]
async fn embeddings_are_those_of_the_reference() {
    let Some([image, text, vocabulary]) = files().await else {
        return;
    };
    let clip = OrtClip::load(&image, &text, &vocabulary).unwrap();
    assert_eq!(clip.model_id(), image.sha256);
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/clip_reference.json")).unwrap();
    for spec in reference["images"].as_array().unwrap() {
        let embedding = clip.embed_image(drawn(spec)).await.unwrap();
        let similarity = alike(&embedding, &floats(&spec["embedding"]));
        eprintln!("{similarity:.6} {}", spec["name"]);
        assert!(similarity >= ALIKE, "{similarity} {}", spec["name"]);
    }
    for spec in reference["texts"].as_array().unwrap() {
        let said = spec["text"].as_str().unwrap();
        let embedding = clip.embed_text(said).await.unwrap();
        let similarity = alike(&embedding, &floats(&spec["embedding"]));
        eprintln!("{similarity:.6} {said}");
        assert!(similarity >= ALIKE, "{similarity} {said}");
    }
}

#[tokio::test]
#[ignore = "needs FALCON_TEST_CLIP_DIR and an ONNX Runtime"]
async fn what_is_not_a_picture_is_the_pictures_fault() {
    let Some([image, text, vocabulary]) = files().await else {
        return;
    };
    let clip = OrtClip::load(&image, &text, &vocabulary).unwrap();
    let refused = clip.embed_image(Bytes::from_static(b"no picture")).await;
    assert!(matches!(refused, Err(CvError::Image(_))), "{refused:?}");
}

/// A file in another's place is refused when it is loaded, by name, and not
/// at the first search.
#[tokio::test]
#[ignore = "needs FALCON_TEST_CLIP_DIR and an ONNX Runtime"]
async fn a_file_in_anothers_place_is_refused() {
    let Some([image, text, vocabulary]) = files().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("short.txt");
    std::fs::write(&path, "#version: 0.2\ni n\n").unwrap();
    let short = ModelStore::ensure(&path, None).await.unwrap();
    for (files, refused) in [
        ([&text, &text, &vocabulary], "CLIP image model"),
        ([&image, &image, &vocabulary], "CLIP text model"),
        ([&image, &text, &short], "CLIP vocabulary"),
    ] {
        let error = OrtClip::load(files[0], files[1], files[2])
            .unwrap_err()
            .to_string();
        assert!(error.contains(refused), "{error}");
    }
}
