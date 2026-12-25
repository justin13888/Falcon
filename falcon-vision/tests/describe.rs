//! Model-gated integration tests for descriptions (adr/0083): Falcon's
//! sentences against those in `fixtures/describe_reference.json`, which
//! `fixtures/describe_reference.py` made with the same models.
//!
//! Ignored by default: they need the four pinned files and a working ONNX
//! Runtime, neither of which lives in the repository. They never download
//! anything; fetch the files first and name their directory:
//!
//! ```sh
//! falcon models fetch --dir target/models --model smolvlm-vision \
//!   --model smolvlm-embeddings --model smolvlm-decoder --model smolvlm-vocabulary
//! FALCON_TEST_SMOLVLM_DIR=$PWD/target/models \
//!   cargo test -p falcon-vision --test describe -- --ignored
//! ```

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::print_stderr)]

use std::io::Cursor;
use std::path::PathBuf;

use bytes::Bytes;
use falcon_vision::{CvError, Describer as _, ModelHandle, ModelStore, OrtSmolVlm};
use image::{ImageFormat, Rgb, RgbImage};
use serde_json::Value;

/// The vision model, the token embeddings, the decoder and the vocabulary,
/// or `None` to skip.
async fn files() -> Option<[ModelHandle; 4]> {
    let Ok(dir) = std::env::var("FALCON_TEST_SMOLVLM_DIR") else {
        eprintln!("FALCON_TEST_SMOLVLM_DIR unset; skipping");
        return None;
    };
    let dir = PathBuf::from(dir);
    let open = async |file: &str| ModelStore::ensure(dir.join(file), None).await.unwrap();
    Some([
        open("smolvlm-vision.onnx").await,
        open("smolvlm-embeddings.onnx").await,
        open("smolvlm-decoder.onnx").await,
        open("smolvlm-vocabulary.json").await,
    ])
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

/// The same sentences as the reference's, and what is not a picture is the
/// picture's fault and not the model's.
#[tokio::test]
#[ignore = "needs FALCON_TEST_SMOLVLM_DIR and an ONNX Runtime"]
async fn pictures_are_described_as_the_reference_does() {
    let Some([vision, embeddings, decoder, vocabulary]) = files().await else {
        return;
    };
    let model = OrtSmolVlm::load(&vision, &embeddings, &decoder, &vocabulary).unwrap();
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/describe_reference.json")).unwrap();
    for spec in reference["images"].as_array().unwrap() {
        let said = model.describe(drawn(spec)).await.unwrap();
        assert_eq!(
            said.as_deref(),
            spec["sentence"].as_str(),
            "{}",
            spec["name"]
        );
    }
    let refused = model.describe(Bytes::from_static(b"no picture")).await;
    assert!(matches!(refused, Err(CvError::Image(_))), "{refused:?}");
}

/// A file in another's place is refused when it is loaded, by name, and not
/// at the first picture.
#[tokio::test]
#[ignore = "needs FALCON_TEST_SMOLVLM_DIR and an ONNX Runtime"]
async fn a_file_in_anothers_place_is_refused() {
    let Some([vision, embeddings, decoder, vocabulary]) = files().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("another.json");
    std::fs::write(&path, r#"{"a": 0}"#).unwrap();
    let another = ModelStore::ensure(&path, None).await.unwrap();
    for (files, refused) in [
        (
            [&decoder, &embeddings, &decoder, &vocabulary],
            "pixel_values",
        ),
        ([&vision, &vision, &decoder, &vocabulary], "input_ids"),
        (
            [&vision, &embeddings, &embeddings, &vocabulary],
            "inputs_embeds",
        ),
        ([&vision, &embeddings, &decoder, &another], "another.json"),
    ] {
        let [v, e, d, w] = files;
        let error = OrtSmolVlm::load(v, e, d, w).unwrap_err().to_string();
        assert!(error.contains(refused), "{error}");
    }
}
