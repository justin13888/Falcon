//! COCO 80-class labels and groupings.

/// The 80 COCO classes in the order YOLOv8 / YOLOX produce them.
pub const COCO_CLASSES: [&str; 80] = [
    "person",
    "bicycle",
    "car",
    "motorcycle",
    "airplane",
    "bus",
    "train",
    "truck",
    "boat",
    "traffic light",
    "fire hydrant",
    "stop sign",
    "parking meter",
    "bench",
    "bird",
    "cat",
    "dog",
    "horse",
    "sheep",
    "cow",
    "elephant",
    "bear",
    "zebra",
    "giraffe",
    "backpack",
    "umbrella",
    "handbag",
    "tie",
    "suitcase",
    "frisbee",
    "skis",
    "snowboard",
    "sports ball",
    "kite",
    "baseball bat",
    "baseball glove",
    "skateboard",
    "surfboard",
    "tennis racket",
    "bottle",
    "wine glass",
    "cup",
    "fork",
    "knife",
    "spoon",
    "bowl",
    "banana",
    "apple",
    "sandwich",
    "orange",
    "broccoli",
    "carrot",
    "hot dog",
    "pizza",
    "donut",
    "cake",
    "chair",
    "couch",
    "potted plant",
    "bed",
    "dining table",
    "toilet",
    "tv",
    "laptop",
    "mouse",
    "remote",
    "keyboard",
    "cell phone",
    "microwave",
    "oven",
    "toaster",
    "sink",
    "refrigerator",
    "book",
    "clock",
    "vase",
    "scissors",
    "teddy bear",
    "hair drier",
    "toothbrush",
];

/// Lookup a class label by index. Returns `"unknown"` for out-of-range
/// indices.
#[must_use]
pub fn label_for_class(idx: usize) -> &'static str {
    COCO_CLASSES.get(idx).copied().unwrap_or("unknown")
}

/// Logical category for a label. Useful for filtering at the UI / API layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LabelCategory {
    Person,
    Vehicle,
    Animal,
    Other,
}

#[must_use]
pub fn categorize(label: &str) -> LabelCategory {
    match label {
        "person" => LabelCategory::Person,
        "bicycle" | "car" | "motorcycle" | "airplane" | "bus" | "train" | "truck" | "boat" => {
            LabelCategory::Vehicle
        }
        "bird" | "cat" | "dog" | "horse" | "sheep" | "cow" | "elephant" | "bear" | "zebra"
        | "giraffe" => LabelCategory::Animal,
        _ => LabelCategory::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_count_is_80() {
        assert_eq!(COCO_CLASSES.len(), 80);
    }

    #[test]
    fn label_lookup_round_trips_known_classes() {
        assert_eq!(label_for_class(0), "person");
        assert_eq!(label_for_class(79), "toothbrush");
        assert_eq!(label_for_class(1000), "unknown");
    }

    #[test]
    fn categorization_matches_expectations() {
        assert_eq!(categorize("person"), LabelCategory::Person);
        assert_eq!(categorize("car"), LabelCategory::Vehicle);
        assert_eq!(categorize("dog"), LabelCategory::Animal);
        assert_eq!(categorize("toothbrush"), LabelCategory::Other);
        assert_eq!(categorize("unknown"), LabelCategory::Other);
    }
}
