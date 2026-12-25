//! Pictures described in a sentence by the models `falcon models fetch`
//! installs (adr/0083), with the CPU time each took.
//!
//! ```text
//! falcon models fetch --dir models --model smolvlm-vision \
//!     --model smolvlm-embeddings --model smolvlm-decoder --model smolvlm-vocabulary
//! ORT_DYLIB_PATH=/path/to/libonnxruntime.so \
//!     cargo run --release -p falcon-vision --example describe_picture -- models PICTURE...
//! ```

#![allow(clippy::print_stdout)]

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Instant;

use falcon_vision::{Describer as _, ModelStore, OrtSmolVlm, ensure_ort_runtime};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let dir = args
        .next()
        .ok_or("usage: describe_picture MODELS PICTURE...")?;
    ensure_ort_runtime()?;
    let open = async |file: &str| ModelStore::ensure(dir.join(file), None).await;
    let model = OrtSmolVlm::load(
        &open("smolvlm-vision.onnx").await?,
        &open("smolvlm-embeddings.onnx").await?,
        &open("smolvlm-decoder.onnx").await?,
        &open("smolvlm-vocabulary.json").await?,
    )?;
    for picture in args {
        let file = std::fs::read(&picture)?.into();
        // It runs on one thread, so the time it takes is the CPU's.
        let started = Instant::now();
        let said = model.describe(file).await?;
        println!(
            "{:.2} s  {}  {}",
            started.elapsed().as_secs_f32(),
            picture
                .file_name()
                .map(Path::new)
                .unwrap_or(&picture)
                .display(),
            said.as_deref().unwrap_or("(nothing)"),
        );
    }
    Ok(())
}
