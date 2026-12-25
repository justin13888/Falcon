---
title: "Event search"
status: draft
---

**Owns:** `falcon-vision/src/clip.rs`, `falcon-vision/src/ort_clip.rs`, `falcon-server/src/event_search.rs`, `falcon-api/src/routes/search.rs`
**Related:** [pipeline.md](pipeline.md#still-frames), [models.md](models.md), [../api/http.md](../api/http.md), [../db/schema.md](../db/schema.md), [../configuration.md](../configuration.md#search)

`GET /api/search?query=a person with a red umbrella` finds events by what they
look like
([ADR 0081](/developer/decisions/0081-search-events-in-words-with-an-opt-in-clip-model/)).
CLIP turns a picture and a text each into 512 numbers, which lie near each
other when the text describes the picture. A search ranks the
[thumbnails](pipeline.md#still-frames) of events by that distance.

## Turning it on

It is off by default.

1. Install the models, 300 MB together: `falcon models fetch --model
   clip-image --model clip-text --model clip-vocabulary`.
2. Set [`search.enabled`](../configuration.md#search).

With a file missing, search stays off and `/api/search` answers 503.

## What to expect

- **English only**, and about the first 75 words of a text.
- **There is always a best match**, even when nothing fits. `score` only ranks
  one search's matches; a good one is often no higher than 0.3.
- Only thumbnails are searched, so only what
  [object detection](detection.md) tracked, each by its best view. Small
  details are lost: CLIP sees the picture at 224 by 224 pixels.
- OpenAI's model card calls surveillance out of scope for CLIP, whose results
  differ between groups of people. Treat a match as a place to look, never as
  evidence of who or what was there.

## How it runs

- One worker embeds every thumbnail without an embedding, newest first, so
  events from before it was turned on follow. It rests three times as long as
  each takes, so it uses at most a quarter of one core. With several servers
  the leader embeds, and each can search.
- Both models stay in memory, up to 800 MB while they load and run.
- A thumbnail that cannot be read is tried again after 10 s, then ever later
  up to an hour, and so is one stored sealed while storage encryption is off.
  One that does not decode is not tried again.
- Each search compares the text with every embedding in its cameras and time
  range, one search at a time.
- An embedding is deleted [with its thumbnail](../stream/retention.md#still-frames)
  and, with storage encryption on, sealed under the camera's data key. Turning
  search off keeps them.
- Another image model embeds every thumbnail anew. Until it is done, a search
  finds only those it has reached. `falcon_search_thumbnails_total` counts
  them.

## Checking the embeddings

`falcon-vision/tests/ort_clip.rs` compares them with those of OpenAI's own
weights in PyTorch, made by `tests/fixtures/clip_reference.py`: cosine 0.999
at least. It needs the models, in `FALCON_TEST_CLIP_DIR`, and ONNX Runtime, so
it is `#[ignore]`d. How relevant matches are on real footage has not been
measured.
