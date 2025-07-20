use rayon::iter::{IntoParallelIterator as _, ParallelIterator as _};

use crate::cv::{inference::load_model, models::ModelType};

mod cv;

fn main() {
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");

    // Load image
    let img_path = "test/ss.jpg".to_string();

    let img = image::open(&img_path)
        .map_err(|err| format!("Failed to load image {img_path}.\nError: {err}"))
        .unwrap();

    type B = burn::backend::ndarray::NdArray;
    let device = burn::backend::ndarray::NdArrayDevice::Cpu;

    let model = load_model::<B>(tokio.handle().clone(), ModelType::YoloxTiny, device)
        .map_err(|err| format!("Failed to load model.\nError: {err}"))
        .unwrap();

    let detections = (0..1)
        .into_par_iter()
        .map(|_| cv::inference::detect_from_image(&model, img.clone()))
        .collect::<Vec<_>>();

    for detection in detections {
        match detection {
            Ok(d) => println!("Detection: {:?}", d),
            Err(e) => eprintln!("Error: {}", e),
        }
    }
}
