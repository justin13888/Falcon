use anyhow::Result;
use burn::{prelude::Backend, tensor::Tensor};

use crate::cv::models::objects::CocoClass;

pub(crate) mod objects;

pub enum ModelType {
    YoloxTiny,
}

pub type ModelInput<B> = Tensor<B, 4>; // [B, C, H, W]
pub type ModelOutput<B> = Result<Tensor<B, 3>>;

pub(crate) struct Model<B: Backend> {
    pub sender: crossbeam::channel::Sender<(ModelInput<B>, oneshot::Sender<ModelOutput<B>>)>,
    pub device: B::Device,
    pub resize_height: usize,
    pub resize_width: usize,
}

impl<B: Backend> Model<B> {
    pub fn forward(&self, tensor: Tensor<B, 4>) -> ModelOutput<B> {
        let (sender, receiver) = oneshot::channel();

        if let Err(e) = self.sender.try_send((tensor, sender)) {
            return Err(anyhow::anyhow!(
                "Failed to send tensor to model for inference.\nError: {e}"
            ));
        }

        match receiver.recv() {
            Ok(res) => match res {
                Ok(tensor) => Ok(tensor),
                Err(e) => Err(anyhow::anyhow!("Model inference failed: {e}")),
            },
            Err(e) => Err(anyhow::anyhow!(
                "Failed to receive tensor from model after inference: {e}"
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DetectedItem {
    pub label: DetectedItemLabel,
    pub confidence: f32,
    pub bbox: [f32; 4], // [x1, y1, x2, y2]
}

impl std::fmt::Display for DetectedItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DetectedItem:\n\tLabel: {}\n\tConfidence: {:.2}\n\tBounding Box: [{:.2}, {:.2}, {:.2}, {:.2}]",
            Into::<String>::into(self.label.clone()),
            self.confidence,
            self.bbox[0],
            self.bbox[1],
            self.bbox[2],
            self.bbox[3]
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DetectedItemLabel {
    Person,
    Animal { class: CocoClass },
    Vehicle { class: CocoClass },
    Unknown,
    Other { class: CocoClass },
}

impl Into<String> for DetectedItemLabel {
    fn into(self) -> String {
        match self {
            DetectedItemLabel::Person => "person".to_string(),
            DetectedItemLabel::Animal { class } => class.to_string(),
            DetectedItemLabel::Vehicle { class } => class.to_string(),
            DetectedItemLabel::Unknown => "unknown".to_string(),
            DetectedItemLabel::Other { class } => class.to_string(),
        }
    }
}

impl Into<DetectedItemLabel> for CocoClass {
    fn into(self) -> DetectedItemLabel {
        match self {
            "person" => DetectedItemLabel::Person,
            "cat" | "dog" | "horse" | "sheep" | "cow" | "elephant" | "bear" | "zebra"
            | "giraffe" => DetectedItemLabel::Animal { class: self },
            "car" | "bicycle" | "motorcycle" | "airplane" | "bus" | "train" | "truck" | "boat" => {
                DetectedItemLabel::Vehicle { class: self }
            }
            "unknown" => DetectedItemLabel::Unknown,
            _ => DetectedItemLabel::Other { class: self },
        }
    }
}
