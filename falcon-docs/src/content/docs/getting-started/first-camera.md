---
title: "Add the first camera"
status: draft
---

## Before you start

On the camera, set:

- the **main stream** to the quality you want to keep. Falcon stores it as it
  is, never re-encoded.
- a **substream** of about 640x360, in **H.264**. Motion and object detection
  read this one. Falcon analyses no H.265.
- a **keyframe interval** of 2 to 4 seconds on both.

## In the web app

Open `/ui`, then Cameras, then Add. The wizard finds ONVIF cameras on the
network, takes the addresses and credentials, and checks the camera the way
`falcon camera doctor` does before it is added. A camera that fails the check
can still be added.

Discovery uses multicast, which does not cross subnets or container networks.
Type the RTSP address when nothing is found.

## From a terminal

Any machine with the `falcon` binary and access to the server:

```bash
falcon login --server https://falcon.example.com alice
export CAM_PW=…
falcon cameras add "Front door" rtsp://192.0.2.10/stream1 \
  --substream-url rtsp://192.0.2.10/stream2 \
  --username viewer --password-env CAM_PW
```

`falcon camera doctor` tests a camera without a server
([report](../reference/camera-report-v2.md)).

Many cameras at once: write a file like `deploy/cameras.example.toml` and run
`falcon config import`
([format](../reference/configuration.md#cameraslabel)).

## Check that it records

- The camera's page shows live video and its health.
- `GET /api/system/camera-health` shows its bitrate and gaps.

**A camera added through the web app or the API records continuously and keeps
its footage forever** until you set its
[recording](../concepts/recording.md). When the disk fills up, the
oldest footage is deleted first.

## What is on from the start

| | |
| --- | --- |
| Object detection | on; the image ships the model |
| Faces | on, but does nothing until you [install the models](../reference/models.md), which are licensed for non-commercial use only |
| [Plates, event search, event descriptions](../concepts/recognition.md), [sounds](../concepts/analysis.md#sounds) | off |
| [Alerts](../concepts/alerts.md) | recorded only for rules you create |
| Off-site [backup](../operations/backup.md) | off until you configure a replica |
