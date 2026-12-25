---
title: "Event descriptions"
status: draft
---

**Owns:** `falcon-vision/src/describe.rs`, `falcon-vision/src/describe/`, `falcon-server/src/event_descriptions.rs`, `falcon-server/src/thumbnail_worker.rs`, `falcon-server/src/wiring/wire_describe.rs`
**Related:** [search.md](search.md), [models.md](models.md), [../api/http.md](../api/http.md), [../db/schema.md](../db/schema.md), [../configuration.md](../configuration.md#descriptions)

A small model on this server writes one English sentence about each review
item, from its [thumbnail](pipeline.md#still-frames)
([ADR 0083](/developer/decisions/0083-describe-events-in-a-sentence-with-an-opt-in/)).
It is **experimental**. The sentence is `description` on a review item in the
API, and is shown under its picture in the web app.

## Turning it on

It is off by default.

1. Install the models, 261 MB together: `falcon models fetch --model
   smolvlm-vision --model smolvlm-embeddings --model smolvlm-decoder --model
   smolvlm-vocabulary`.
2. Set [`descriptions.enabled`](../configuration.md#descriptions).

With a file missing nothing is described, and the server logs a warning.

## What to expect

- **It is often wrong**, about details and about small or dark pictures. Of 24
  crops of everyday photos, 22 were described by what they show. Made dark and
  96 pixels wide, 10 were. Results on real footage have not been measured.
- Look at the picture before acting. A description is never evidence, is not
  searched and raises no alert.
- **Nobody is named.** The model is given only the picture, and can write only
  lowercase words, with no digits. A name printed in the picture could still be
  written in lowercase. "Man" and "woman" are guesses from looks.
- It comes after the event, from seconds to hours later when many wait. Events
  and alerts do not carry it.

## How it runs

- One worker describes what has no description, newest first, so events from
  before it was turned on follow. It rests three times as long as each takes,
  so it uses at most a quarter of one core. With several servers the leader
  describes. [Search](search.md) has its own such worker.
- A description took 1.3 s on one thread of a Ryzen 9 7900X. The process
  peaked at 680 MB, and the models stay in memory.
- Failures are retried as [search](search.md#how-it-runs) retries them. A
  picture that does not decode, or of which the model says nothing, is not
  tried again. `falcon_descriptions_total` counts them.
- A description is deleted [with its thumbnail](../stream/retention.md#still-frames)
  and, with storage encryption on, sealed under the camera's data key. Turning
  descriptions off keeps those there are, and they are still shown.
- Another model describes only events without a description.

## Checking the model

`falcon-vision/tests/describe.rs` compares the sentences with those of a second
implementation in Python, `tests/fixtures/describe_reference.py`, on the same
pixels. It needs the models, in `FALCON_TEST_SMOLVLM_DIR`, and ONNX Runtime, so
it is `#[ignore]`d. `cargo run --release -p falcon-vision --example
describe_picture` describes pictures of your own.
