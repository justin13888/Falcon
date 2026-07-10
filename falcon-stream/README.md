# falcon-stream

Video streaming for [Falcon](../README.md): RTSP/HTTP camera ingest behind a
mockable trait, the fMP4 muxer, the per-camera recorder and retention
sweeper, the per-camera HLS assembler, and the supervisor that keeps each
camera's task chain alive.

Published as a library; the orchestration lives in `falcon-server`.

Design is owned by the docs — do not duplicate it here:

- Ingest and the frame contract: [`docs/stream/ingest.md`](../docs/stream/ingest.md)
- Recorder, motion gate, muxer: [`docs/stream/recording.md`](../docs/stream/recording.md)
- Keyframe tee and pipeline: [`docs/stream/keyframes.md`](../docs/stream/keyframes.md)
- HLS assembly: [`docs/stream/hls.md`](../docs/stream/hls.md)
- Retention: [`docs/stream/retention.md`](../docs/stream/retention.md)
- Camera supervision: [`docs/stream/supervision.md`](../docs/stream/supervision.md)
