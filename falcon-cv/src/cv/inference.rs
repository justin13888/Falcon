use std::sync::Arc;

use anyhow::Result;

use crossbeam::channel::TryRecvError;
use image::DynamicImage;
use parking_lot::{Condvar, Mutex};
use tokio::runtime::Handle;
use yolox_burn::model::{boxes::nms, weights, yolox::Yolox};

use burn::tensor::{Device, Element, Tensor, TensorData, backend::Backend};

use crate::cv::models::{
    DetectedItem, DetectedItemLabel, Model, ModelInput, ModelOutput, ModelType,
    objects::{COCO_CLASSES, CocoClass},
};

fn to_tensor<B: Backend, T: Element>(
    data: Vec<T>,
    shape: [usize; 3],
    device: &Device<B>,
) -> Tensor<B, 3> {
    Tensor::<B, 3>::from_data(
        TensorData::new(data, shape).convert::<B::FloatElem>(),
        device,
    )
    // [H, W, C] -> [C, H, W]
    .permute([2, 0, 1])
}

pub fn load_model<B: Backend>(
    tokio_handle: Handle,
    model_type: ModelType,
    device: B::Device,
) -> Result<Model<B>> {
    let channel_size = 10;

    let (sender, receiver) = crossbeam::channel::bounded::<(
        ModelInput<B>,
        oneshot::Sender<ModelOutput<B>>,
    )>(channel_size);

    let model: Yolox<B> = match model_type {
        ModelType::YoloxTiny => Yolox::yolox_tiny_pretrained(weights::YoloxTiny::Coco, &device),
    }
    .map_err(|err| anyhow::anyhow!("Failed to load pre-trained weights.\nError: {err}"))?;

    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let ready_clone = Arc::clone(&ready);

    let _ = tokio_handle.spawn_blocking(move || {
        loop {
            let &(ref lock, ref cvar) = &*ready_clone;
            *lock.lock() = true;
            cvar.notify_one();

            match receiver.try_recv() {
                Ok((tensor, results_sender)) => {
                    let result = model.forward(tensor);
                    let e = results_sender.send(Ok(result));
                    if let Err(e) = e {
                        // TODO: error handling
                        eprintln!("Failed to send results from model inference.\nError: {e}");
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    // Channel disconnected, exit the loop
                    eprintln!("Model inference channel disconnected. Exiting.");
                    break;
                }
                Err(TryRecvError::Empty) => {
                    // No messages available, continue waiting for new ones
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    });

    // wait until receiver is ready
    let &(ref lock, ref cvar) = &*ready;
    let mut started = lock.lock();
    if !*started {
        cvar.wait(&mut started);
    }

    Ok(Model {
        sender,
        device,
        resize_height: 416,
        resize_width: 416,
    })
}

pub fn detect_from_image<B: Backend>(
    model: &Model<B>,
    img: DynamicImage,
) -> Result<Vec<DetectedItem>> {
    let height = model.resize_height;
    let width = model.resize_width;

    // Resize image to model input size
    let resized_img = img.resize_exact(
        width as u32,
        height as u32,
        image::imageops::FilterType::Triangle, // also known as bilinear in 2D
    );

    // Forward pass
    let x = to_tensor(
        resized_img.into_rgb8().into_raw(),
        [height, width, 3],
        &model.device,
    )
    .unsqueeze::<4>(); // [B, C, H, W]
    let out = model.forward(x)?;

    // Post-processing
    let [_, num_boxes, num_outputs] = out.dims();
    if num_boxes == 0 {
        anyhow::bail!("No boxes detected.");
    }

    let boxes = out.clone().slice([0..1, 0..num_boxes, 0..4]);
    let obj_scores = out.clone().slice([0..1, 0..num_boxes, 4..5]);
    let cls_scores = out.slice([0..1, 0..num_boxes, 5..num_outputs]);
    let scores = cls_scores * obj_scores;
    let boxes = nms(boxes, scores, 0.65, 0.5);

    // Get detected classes
    let detected = boxes[0]
        .iter()
        .enumerate()
        .map(|(class_idx, b)| {
            let image_h = img.height() as f32;
            let image_w = img.width() as f32;
            let ratio = [image_w / width as f32, image_h / height as f32];

            b.iter()
                .map(|b| {
                    let xmin = (b.xmin * ratio[0]).clamp(0., image_w as f32 - 1.);
                    let ymin = (b.ymin * ratio[1]).clamp(0., image_h as f32 - 1.);
                    let xmax = (b.xmax * ratio[0]).clamp(0., image_w as f32 - 1.);
                    let ymax = (b.ymax * ratio[1]).clamp(0., image_h as f32 - 1.);

                    let class_name: &CocoClass = COCO_CLASSES.get(class_idx).unwrap_or(&"unknown");

                    DetectedItem {
                        label: Into::<DetectedItemLabel>::into(*class_name),
                        confidence: b.confidence,
                        bbox: [xmin, ymin, xmax, ymax],
                    }
                })
                .collect::<Vec<_>>()
        })
        .flatten()
        .collect::<Vec<_>>();

    Ok(detected)
}
