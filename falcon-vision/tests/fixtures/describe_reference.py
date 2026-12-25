# /// script
# requires-python = ">=3.11"
# dependencies = ["onnxruntime==1.23.2", "tokenizers<0.23", "pillow", "numpy"]
# ///
"""Writes describe_reference.json, what Falcon's descriptions are held to.

The question's tokens come from SmolVLM's own tokenizer, and the sentences
from this second implementation of its ONNX export, run on the pinned files.
DIR holds those, as `falcon models fetch` names them, and `tokenizer.json` of
huggingface.co/HuggingFaceTB/SmolVLM-256M-Instruct at revision
d039ab0d4b9311b617e8ffec1d06c8464364aeb3:

    uv run falcon-vision/tests/fixtures/describe_reference.py DIR [PICTURE...]

With pictures it prints what it says of those instead. The images of the
reference are drawn from their rectangles, so no photo has to be kept.
"""

import json
import pathlib
import re
import sys

import numpy as np
import onnxruntime as ort
from PIL import Image
from tokenizers import Tokenizer

QUESTION = (
    "<|im_start|>User:<fake_token_around_image><global-img>"
    + "<image>" * 64
    + "<fake_token_around_image>Describe this image in one sentence.<end_of_utterance>\n"
    "Assistant: The image shows"
)
PLAIN = re.compile(r"Ġ?[a-z]+|,|\.|-|'s")
MOST_TOKENS = 40

# Each image is a size, a background and rectangles [x, y, w, h], then colour.
# They have the size the model sees, as two libraries never scale a picture to
# the same pixels, and one pixel can change a word.
IMAGES = [
    {
        "name": "red car on a road",
        "size": [512, 512],
        "background": [135, 180, 225],
        "rectangles": [
            [[0, 300, 512, 212], [90, 90, 95]],
            [[70, 230, 372, 114], [200, 20, 25]],
            [[150, 160, 206, 74], [200, 20, 25]],
            [[166, 174, 78, 55], [190, 220, 235]],
            [[256, 174, 78, 55], [190, 220, 235]],
            [[114, 315, 68, 68], [20, 20, 20]],
            [[331, 315, 68, 68], [20, 20, 20]],
        ],
    },
    {
        "name": "person in blue",
        "size": [512, 512],
        "background": [120, 150, 100],
        "rectangles": [
            [[232, 60, 48, 58], [225, 180, 150]],
            [[208, 120, 96, 176], [30, 60, 190]],
            [[214, 296, 38, 170], [40, 40, 50]],
            [[260, 296, 38, 170], [40, 40, 50]],
        ],
    },
    {
        "name": "brown box",
        "size": [512, 512],
        "background": [240, 240, 240],
        "rectangles": [[[106, 106, 214, 160], [150, 75, 0]]],
    },
]


def draw(spec):
    image = Image.new("RGB", spec["size"], tuple(spec["background"]))
    for (x, y, w, h), colour in spec["rectangles"]:
        image.paste(tuple(colour), (x, y, x + w, y + h))
    return image


class Model:
    def __init__(self, source):
        options = ort.SessionOptions()
        options.intra_op_num_threads = 1
        self.vision, self.embeddings, self.decoder = (
            ort.InferenceSession(
                source / f"smolvlm-{part}.onnx", options, ["CPUExecutionProvider"]
            )
            for part in ("vision", "embeddings", "decoder")
        )
        self.tokenizer = Tokenizer.from_file(str(source / "tokenizer.json"))
        self.question = self.tokenizer.encode(QUESTION, add_special_tokens=False).ids
        self.end = self.tokenizer.token_to_id("<end_of_utterance>")
        self.refused = np.ones(self.tokenizer.get_vocab_size(), bool)
        for piece, token in self.tokenizer.get_vocab().items():
            if PLAIN.fullmatch(piece) or token == self.end:
                self.refused[token] = False

    def embed(self, tokens):
        return self.embeddings.run(None, {"input_ids": np.array([tokens])})[0]

    def describe(self, image):
        image = image.convert("RGB").resize((512, 512), Image.LANCZOS)
        pixels = (np.asarray(image, np.float32) / 255 - 0.5) / 0.5
        features = self.vision.run(
            None,
            {
                "pixel_values": pixels.transpose(2, 0, 1)[None, None],
                "pixel_attention_mask": np.ones((1, 1, 512, 512), bool),
            },
        )[0]
        asked = np.array(self.question)
        embedded = self.embed(self.question)
        embedded[0, asked == self.tokenizer.token_to_id("<image>")] = features[0]
        past = {
            i.name: np.zeros((1, i.shape[1], 0, i.shape[3]), np.float32)
            for i in self.decoder.get_inputs()
            if i.name.startswith("past_key_values")
        }
        names = [o.name for o in self.decoder.get_outputs()]
        said, read = [], 0
        while len(said) < MOST_TOKENS:
            new = embedded.shape[1]
            answers = self.decoder.run(
                None,
                {
                    "inputs_embeds": embedded,
                    "attention_mask": np.ones((1, read + new), np.int64),
                    "position_ids": np.arange(read, read + new)[None],
                    **past,
                },
            )
            read += new
            answers = dict(zip(names, answers))
            scores = np.where(self.refused, -np.inf, answers.pop("logits")[0, -1])
            token = int(scores.argmax())
            if token == self.end:
                break
            said.append(token)
            if self.tokenizer.id_to_token(token) == ".":
                break
            past = {n.replace("present", "past_key_values"): v for n, v in answers.items()}
            embedded = self.embed([token])
        text = self.tokenizer.decode(said).strip(" ,.-")
        return text[:1].upper() + text[1:] + ("." if len(said) < MOST_TOKENS else "…")


def main():
    model = Model(pathlib.Path(sys.argv[1]))
    if pictures := sys.argv[2:]:
        for picture in pictures:
            print(pathlib.Path(picture).name, model.describe(Image.open(picture)), sep="  ")
        return
    pieces = {model.tokenizer.id_to_token(t): t for t in model.question}
    reference = {
        "question": model.question,
        # The special tokens past the vocabulary file are left out, as there.
        "pieces": {piece: t for piece, t in pieces.items() if t < 49152},
        "images": [{**i, "sentence": model.describe(draw(i))} for i in IMAGES],
    }
    out = pathlib.Path(__file__).with_name("describe_reference.json")
    out.write_text(json.dumps(reference, ensure_ascii=False, separators=(",", ":")) + "\n")
    for image in reference["images"]:
        print(image["name"], image["sentence"], sep=": ")


if __name__ == "__main__":
    main()
