---
title: "Analysis"
status: draft
---

Falcon looks for motion and objects on the CPU, with no GPU. Analysis can fall
behind, fail or be off, and recording goes on.

```mermaid title="From a frame to an alert"
flowchart LR
  sub[Substream]:::external --> decode[Decode, 5 fps]:::server
  decode --> motion[Motion]:::server
  motion --> detect[Detect objects]:::server
  detect --> track[Track]:::server
  track --> review[(Review item)]:::store
  track --> extras[Faces, plates]:::server
  review --> alerts[Alerts]:::server
```

1. The camera's H.264 substream is decoded, and sampled at
   `detection.analysis_fps`. Without a substream, only the main stream's
   keyframes are analysed.
2. Frames are compared with a slowly learnt background. Lighting changes,
   noise, and things that stay put are ignored.
3. The detector runs only on regions with motion or a tracked object.
4. An object is reported once the median confidence of its latest frames
   reaches `detection.confidence_threshold`.

Falcon analyses **H.264 only**. An H.265 camera needs an H.264 substream.

## Review items

Objects seen close together in time are grouped into one review item, which
closes once none has been seen for 30 s (`detection.review_gap`). It is:

- an **alert** if an object counted in one of the camera's zones, or if the
  camera has no zones;
- a **detection** otherwise.

Each keeps a snapshot, a thumbnail of its best object, and marks: reviewed (per
user), acknowledged, bookmarked, false positive.

**Zones** are polygons with their own labels, smallest object size and
loitering time. An object is in a zone when the bottom centre of its box is.
**Masks** are areas analysis never sees. **Recorded footage is not masked.**

## When the CPU is too slow

A camera whose results come later than `detection.analysis_lag_threshold`
(1 s) is analysed less often, step by step, until they are on time. Its health
shows `analysis-rate`, and `falcon_vision_analysis_shed_steps` is above 0.
Recording is not slowed.

If it stays so: give the camera a smaller substream, mask busy areas, or lower
`analysis_fps` or `max_regions_per_frame`.

## When something is missed

The defaults have not been tuned on real footage.

| Problem | Try |
| --- | --- |
| Objects missed | lower the camera's `motion_luma_threshold`, turn off `motion_contrast_normalization` |
| Small objects missed | raise `motion_frame_height`, use a larger substream |
| `falcon_vision_motion_lightswitch_resets_total` climbs steadily | raise `motion_lightswitch_fraction` |
| Wrong objects reported | raise `confidence_threshold` |
| Motion missed on a camera without a substream | set `motion_min_frames = 1` |

A camera can also start analysis from its own motion events:
[`motion_source`](../reference/configuration.md#cameraslabel).

## Sounds

With `audio.enabled`, **off by default**, camera sound is recorded with the
footage and sorted into `sharp_sound`, `alarm`, `glass_break` and `speech`. A
sound can count as motion (`audio.trigger_recording`). Nothing is transcribed
and nobody is identified.

Recording sound is restricted in many places where video is not. Check before
you turn it on.

Falcon does not download the model. Convert Google's YAMNet to ONNX yourself,
put it at `audio.model_path` and set `audio.model_sha256`.
