# /// script
# requires-python = ">=3.11"
# dependencies = ["torch", "transformers>=4.50,<5", "pillow", "numpy", "ftfy"]
#
# [[tool.uv.index]]
# url = "https://download.pytorch.org/whl/cpu"
# name = "pytorch-cpu"
# explicit = true
#
# [tool.uv.sources]
# torch = { index = "pytorch-cpu" }
# ///
"""Writes clip_reference.json, what tests/ort_clip.rs holds Falcon's CLIP to.

The numbers come from OpenAI's own ViT-B/32 weights in PyTorch and their own
tokenizer, not from the ONNX exports Falcon runs. DIR holds the files of
huggingface.co/openai/clip-vit-base-patch32 at revision
3d74acf9a28c67741b2f4f2ea7635f0aaf6f0268, downloaded beforehand:

    uv run falcon-vision/tests/fixtures/clip_reference.py DIR

The images are drawn from their rectangles, so no photo has to be kept.
"""

import json
import pathlib
import sys

import numpy as np
import torch
from PIL import Image
from transformers import CLIPModel, CLIPProcessor

# Each image is a size, a background and rectangles [x, y, w, h], then colour.
# The size of the second is not square, so it is padded as Falcon pads one.
IMAGES = [
    {
        "name": "red car on a road",
        "size": [224, 224],
        "background": [135, 180, 225],
        "rectangles": [
            [[0, 130, 224, 94], [90, 90, 95]],
            [[30, 100, 164, 50], [200, 20, 25]],
            [[65, 70, 90, 32], [200, 20, 25]],
            [[72, 76, 34, 24], [190, 220, 235]],
            [[112, 76, 34, 24], [190, 220, 235]],
            [[50, 138, 30, 30], [20, 20, 20]],
            [[145, 138, 30, 30], [20, 20, 20]],
        ],
    },
    {
        "name": "person in blue, tall",
        "size": [120, 320],
        "background": [120, 150, 100],
        "rectangles": [
            [[45, 20, 30, 36], [225, 180, 150]],
            [[30, 58, 60, 110], [30, 60, 190]],
            [[34, 168, 24, 120], [40, 40, 50]],
            [[62, 168, 24, 120], [40, 40, 50]],
        ],
    },
    {
        "name": "small and wide",
        "size": [96, 48],
        "background": [240, 240, 240],
        "rectangles": [[[20, 10, 40, 30], [150, 75, 0]]],
    },
]

TEXTS = [
    "a red car",
    "a person in a blue jacket",
    "someone carrying a package at the front door",
    "dog",
    "It's  THEIR van, isn't it?  (No. 42)",
    "naïve café 👋",
    "antidisestablishmentarianism",
    # Longer than the 77 tokens CLIP reads.
    "a man walks his dog past the gate " * 12,
]

MEAN = [0.48145466, 0.4578275, 0.40821073]


def draw(spec):
    image = Image.new("RGB", spec["size"], tuple(spec["background"]))
    for (x, y, w, h), colour in spec["rectangles"]:
        image.paste(tuple(colour), (x, y, x + w, y + h))
    return image


def squared(image):
    side = max(image.size)
    canvas = Image.new("RGB", (side, side), tuple(round(m * 255) for m in MEAN))
    canvas.paste(image, ((side - image.width) // 2, (side - image.height) // 2))
    return canvas


def unit(features):
    features = features / features.norm(dim=-1, keepdim=True)
    return [[round(float(v), 7) for v in row] for row in features]


def merges(source, tokenizer):
    """The merges any of TEXTS could use, in order: enough to split them."""
    said = {"".join(tokenizer.tokenize(t)).replace("</w>", " ") for t in TEXTS}
    lines = (pathlib.Path(source) / "merges.txt").read_text("utf-8").splitlines()[1:]
    used = []
    for line in lines:
        joined = line.replace(" ", "").replace("</w>", " ")
        if any(joined in text for text in said):
            used.append(line)
    return used


def main():
    source = sys.argv[1]
    model = CLIPModel.from_pretrained(source).eval()
    processor = CLIPProcessor.from_pretrained(source, use_fast=False)
    with torch.no_grad():
        pixels = processor(
            images=[squared(draw(i)) for i in IMAGES], return_tensors="pt"
        )
        images = unit(model.get_image_features(**pixels))
        texts = []
        for text in TEXTS:
            tokens = processor(text=[text], return_tensors="pt", truncation=True)
            texts.append(
                {
                    "text": text,
                    "tokens": tokens["input_ids"][0].tolist(),
                    "pieces": processor.tokenizer.tokenize(text),
                    "embedding": unit(model.get_text_features(**tokens))[0],
                }
            )
    reference = {
        "images": [{**i, "embedding": e} for i, e in zip(IMAGES, images)],
        "texts": texts,
        "merges": merges(source, processor.tokenizer),
    }
    out = pathlib.Path(__file__).with_name("clip_reference.json")
    out.write_text(json.dumps(reference, ensure_ascii=False, separators=(",", ":")) + "\n")
    print(np.round(np.array(images) @ np.array([t["embedding"] for t in texts]).T, 3))


if __name__ == "__main__":
    main()
