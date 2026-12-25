//! Licence plates read on photos of vehicles, by the models `falcon models
//! fetch` installs, and how often the text is right (adr/0080).
//!
//! ```text
//! falcon models fetch --dir models
//! falcon models fetch --dir models --model plate-detector --model plate-reader
//! ORT_DYLIB_PATH=/path/to/libonnxruntime.so \
//!     cargo run --release -p falcon-vision --example plate_reading -- models PHOTOS
//! ```
//!
//! As in a running server, a plate is only looked for on a car, truck or bus
//! the object detector found. `PHOTOS` holds images, each with a `.txt` of the
//! same name saying where the plate is and what it says, as in the
//! `endtoend` sets of <https://github.com/openalpr/benchmarks> the pinned
//! models were accepted on:
//!
//! ```text
//! eu1.jpg <tab> x <tab> y <tab> width <tab> height <tab> M5XSX
//! ```
//!
//! A server additionally waits until several frames agree.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use falcon_core::PlateConfig;
use falcon_vision::{
    BoundingBox, ModelStore, ObjectDetector, OrtPlateReader, OrtYoloDetector, PlateRead,
    PlateReader, YoloConfig, ensure_ort_runtime,
};
use image::DynamicImage;

/// One photo's label.
struct Labelled {
    image: PathBuf,
    plate: BoundingBox,
    text: String,
}

fn labelled(label: &Path) -> Result<Labelled, Box<dyn Error>> {
    let line = std::fs::read_to_string(label)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [image, x, y, width, height, text, ..] = fields.as_slice() else {
        return Err(format!("{}: not a label", label.display()).into());
    };
    let (x, y): (f32, f32) = (x.parse()?, y.parse()?);
    let (width, height): (f32, f32) = (width.parse()?, height.parse()?);
    Ok(Labelled {
        image: label.with_file_name(image),
        plate: BoundingBox {
            xmin: x,
            ymin: y,
            xmax: x + width,
            ymax: y + height,
        },
        text: (*text).to_owned(),
    })
}

fn overlap(a: &BoundingBox, b: &BoundingBox) -> bool {
    a.xmin < b.xmax && b.xmin < a.xmax && a.ymin < b.ymax && b.ymin < a.ymax
}

/// The surest read of the labelled plate, and how long each look took.
async fn read_photo(
    photo: &Labelled,
    vehicles: &OrtYoloDetector,
    reader: &OrtPlateReader,
    looks: &mut Vec<Duration>,
) -> Result<Option<PlateRead>, Box<dyn Error>> {
    let image = image::open(&photo.image)?.into_rgb8();
    let mut best: Option<PlateRead> = None;
    for found in vehicles
        .detect(DynamicImage::ImageRgb8(image.clone()))
        .await?
    {
        if !["car", "truck", "bus"].contains(&found.label.as_str()) {
            continue;
        }
        let (x, y) = (found.bbox.xmin.max(0.0), found.bbox.ymin.max(0.0));
        let (width, height) = (found.bbox.xmax - x, found.bbox.ymax - y);
        let crop =
            image::imageops::crop_imm(&image, x as u32, y as u32, width as u32, height as u32)
                .to_image();
        let started = Instant::now();
        let read = reader.read_plate(crop).await?;
        looks.push(started.elapsed());
        let Some(mut read) = read else {
            continue;
        };
        read.bbox.xmin += x;
        read.bbox.xmax += x;
        read.bbox.ymin += y;
        read.bbox.ymax += y;
        if overlap(&read.bbox, &photo.plate)
            && best.as_ref().is_none_or(|b| b.confidence < read.confidence)
        {
            best = Some(read);
        }
    }
    Ok(best)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let (Some(models), Some(photos)) = (args.next(), args.next()) else {
        return Err("usage: plate_reading MODELS PHOTOS".into());
    };
    ensure_ort_runtime()?;
    let vehicles = OrtYoloDetector::load(
        &ModelStore::ensure(models.join("yolo11n.onnx"), None).await?,
        YoloConfig::default(),
    )?;
    let reader = OrtPlateReader::load(
        &ModelStore::ensure(models.join("plate-detector.onnx"), None).await?,
        &ModelStore::ensure(models.join("plate-reader.onnx"), None).await?,
    )?;
    let min_confidence = PlateConfig::default().min_confidence;

    let mut labels: Vec<PathBuf> = std::fs::read_dir(photos)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|e| e == "txt"))
        .collect();
    labels.sort();
    let (mut counted, mut right) = (0u32, 0u32);
    let mut looks = Vec::new();
    for label in &labels {
        let photo = labelled(label)?;
        let read = read_photo(&photo, &vehicles, &reader, &mut looks).await?;
        let sure = read
            .as_ref()
            .is_some_and(|r| r.confidence >= min_confidence);
        let same = read.as_ref().is_some_and(|r| r.text == photo.text);
        counted += u32::from(sure);
        right += u32::from(sure && same);
        println!(
            "{:<10} {:<10} {:.2} {}",
            photo.text,
            read.as_ref().map_or("-", |r| r.text.as_str()),
            read.as_ref().map_or(0.0, |r| r.confidence),
            match (sure, same) {
                (true, true) => "right",
                (true, false) => "WRONG",
                (false, _) => "not counted",
            }
        );
    }
    looks.sort_unstable();
    let took = |percent: usize| {
        looks
            .get(looks.len() * percent / 100)
            .copied()
            .unwrap_or_default()
    };
    println!(
        "{} plates; {counted} read with confidence {min_confidence} or more, {right} of them \
         right; a look took {:.1?} (median), {:.1?} (95th percentile)",
        labels.len(),
        took(50),
        took(95),
    );
    Ok(())
}
