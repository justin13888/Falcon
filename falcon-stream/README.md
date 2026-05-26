# falcon-stream

Video streaming for [Falcon](../README.md): RTSP / HTTP ingest behind a
mockable trait, the per-camera recorder + retention sweeper, the per-camera
HLS assembler, and the supervisor that keeps it all alive.

This crate is published as a library only; the orchestration lives in
`falcon-server`.

## Modules

- `ingest` — `CameraIngest` trait + `SyntheticCameraIngest`. The
  production `retina`-based implementation lands together with the
  end-to-end integration tests.
- `muxer` — `SegmentMuxer` trait + the bytes-concatenating placeholder. A
  real fMP4 muxer drops in here without touching the recorder.
- `motion` — `MotionGate` trait + `AlwaysRecord` and `PayloadDeltaGate`.
- `recorder` — buffers frames, cuts segments on keyframe boundaries,
  uploads via `Storage`, persists via `SegmentRepo`, emits
  `SegmentWrittenEvent` on the bus.
- `retention` — periodic sweep that deletes segments older than the
  configured retention window from both storage and DB.
- `supervisor` — per-camera restart loop with exponential backoff and
  state transitions persisted to `cameras.state` / emitted as
  `CameraStateChanged` events.
- `hls` — `HlsAssembler` + `HlsRegistry` and the axum router that serves
  master/media playlists + init/media segments.

## Generating a test RTSP stream

- Install ffmpeg + a local RTSP server (`mediamtx` is what the deploy
  stack uses).
- Loop a clip into it: `ffmpeg -re -stream_loop -1 -i clip.mp4 -c:v libx264 -preset ultrafast -tune zerolatency -g 30 -keyint_min 30 -f rtsp rtsp://localhost:8554/cam`
- Confirm playback: `ffplay rtsp://localhost:8554/cam`
- Point Falcon at it via a `[cameras.front]` block whose `url` is
  `rtsp://localhost:8554/cam`. See [`deploy/falcon.example.toml`](../deploy/falcon.example.toml).
