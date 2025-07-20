# Falcon Stream

All the streaming and recording logic goes here. Tokio is used for async I/O.

## Generating test RTSP stream

- Install ffmpeg
- Generate a test video: `ffmpeg -re -stream_loop -1 -i test_video.mp4 -c copy -f rtsp rtsp://localhost:8554/stream`
- Start a server of your choice at `rtsp://localhost:8554/stream` (e.g. mediamtx)
- Stream video in a loop with RTSP: `ffmpeg -re -stream_loop -1 -i test_video.mp4 -c:v libx264 -preset ultrafast -tune zerolatency -g 30 -keyint_min 30 -f rtsp rtsp://localhost:8554/stream`
- Play the video: `ffplay rtsp://localhost:8554/stream`
