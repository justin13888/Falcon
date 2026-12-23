---
title: "Competitors"
status: draft
---

An audit of six open NVR projects, covering both their source code and their official docs. It records what Falcon ports, what it rejects, and why. Last checked 2026-11-21.

| Project | Revision read | State |
|---|---|---|
| [Frigate](https://github.com/blakeblackshear/frigate) | master `39d1053` | Active. Python with ffmpeg. |
| [Moonfire NVR](https://github.com/scottlamb/moonfire-nvr) | master `5e064ce` | Active. Rust. Recording only, no analytics. |
| [ZoneMinder](https://github.com/ZoneMinder/zoneminder) | master `b6a40e9`, release 1.38.6 | Active. C++, Perl, PHP and MySQL. |
| [motionEye](https://github.com/motioneye-project/motioneye) / [Motion](https://github.com/Motion-Project/motion) | motionEye 0.45.0b1, Motion 4.7.1 | motionEye is active again. motionEyeOS is dead (last release 20200606). |
| [Agent DVR](https://www.ispyconnect.com/docs/agent/) / [iSpy](https://github.com/ispysoftware/iSpy) | docs only (Agent is closed source) | Active. Many features need a subscription. |
| [home_surveillance](https://github.com/BrandonJoffe/home_surveillance) | last commit 2018-03-26 | Abandoned. Python 2. |

The filter used for every row below comes from the v1 plan: self-hosted only, HTTP-only live streaming, CPU-only analysis on an i5-6500, and additive changes where feasible.

## Feature-port matrix

Disposition: **v1** means filed against the `v1` milestone. **future** means filed with the `future` label. **covered** means an existing issue already owns it. **no** means rejected.

| Feature | Seen in | Disposition |
|---|---|---|
| Analysis on the substream, record the main stream as passthrough | ZM `AnalysisSource`, Agent DVR, motionEye users | covered #35 |
| Y-plane (luma) motion as an inference pre-filter | Frigate, ZM `YChannel`, Motion | covered #35 |
| Motion calibration, lightswitch reject, contrast normalisation, static absorption | Frigate, Motion, ZM | covered #68 |
| Model-sized square regions, clustering, median-score false-positive gate | Frigate | v1 #69 |
| Stationary-object skip with periodic re-check | Frigate | covered #35 (tracking), refined #69 |
| Shed analysis fps under CPU pressure, never recording | Agent DVR, ZM `AnalysisFPSLimit` | v1 #70 |
| Camera-side ONVIF motion as a trigger | ZM, Agent DVR | covered #71 |
| One shared detector queue for all cameras | Frigate | covered #35 |
| Faces only on person crops | Frigate, home_surveillance | covered #35 |
| Enroll a face from a detected crop, open-set matching | home_surveillance | v1 #79 |
| Best-object thumbnail scoring | Frigate | covered #36 |
| Alerts vs detections severity, cutoff-based review segments | Frigate | covered #41 |
| Zone semantics: bottom-centre point, inertia, loitering, per-label filters | Frigate, ZM | covered #41 |
| Privacy masks before inference | ZM, Motion | covered #41 |
| Event search with per-user reviewed state | Frigate, ZM filters | covered #76 |
| Retention by tier with pre/post capture | Frigate, ZM, Agent DVR | covered #43 |
| Locked or held footage exempt from retention | ZM, Agent DVR, Frigate exports | covered #73 |
| Disk-pressure eviction by write-bandwidth horizon | Frigate | v1 #74 |
| Home/away arming with schedules | ZM run states, Agent DVR profiles, motionEye | covered #42 |
| Fault alerts: camera lost, recording gap, storage fault | Motion, Agent DVR | v1 #80 |
| Event start/end webhooks with structured payloads | Motion, ZM, Agent DVR | covered #42 |
| Camera groups | Frigate, ZM | v1 #75 |
| Multi-camera timeline review | ZM montage review, Frigate | covered #50 |
| Motion-heatmap timeline scrubbing | Frigate review UI | covered #77 |
| MP4 clip export | all | covered #40 |
| Timelapse export | Frigate, motionEye, Agent DVR | covered #78 (keyframe remux) |
| Store identity marker checked against the DB | Moonfire `dir/mod.rs` | v1 #72 |
| Per-camera RBAC | Frigate, ZM | covered #38 |
| Birdseye composite live view | Frigate | future #81 |
| Directional tripwires, linked cameras | Agent DVR, ZM | future #82 |
| Re-analyse stored footage with current zones | ZM `zma` | future #83 |
| LPR, CLIP semantic search, GenAI descriptions | Frigate, Agent DVR | covered future #62, #63, #66 |
| PTZ tours and auto-tracking | Agent DVR | covered future #61 |
| Web Push, FCM, vendor relays | Frigate, ZM, Agent DVR | no: public relays ([#42](https://github.com/justin13888/Falcon/issues/42)) |
| MJPEG or WebRTC live view | motionEye, home_surveillance, Agent DVR | no: HTTP-only LL-HLS ([#39](https://github.com/justin13888/Falcon/issues/39)) |
| MQTT and Home Assistant coupling | Frigate, Agent DVR | no: removed ([#27](https://github.com/justin13888/Falcon/issues/27)) |
| Shell or script actions, in-process plugins | Motion, ZM, Agent DVR | no: webhooks only |
| Re-encoding recordings, burned-in overlays | ZM, motionEye, Agent DVR | no: passthrough only |
| Closed-set face classifier retrained per enrollment | home_surveillance | no: blocks the pipeline, poorly calibrated |
| Shipping a camera URL-template database | iSpy `Sources.xml` | no: copyrighted. `camera doctor` (#52) and the tested-cameras page (#56) replace it. |
| Multi-server over shared MySQL and NFS | ZM | no: per-camera leases on Postgres ([#46](https://github.com/justin13888/Falcon/issues/46)) |

## Findings by project

### Frigate

- **CPU pipeline.** ffmpeg decodes at detect size and fps (default 5) into shared memory. The frame queue drops frames when full instead of blocking.
- **Motion.** Runs on the Y plane downscaled to 100 px high. It normalises contrast, diffs against a running-average background (alpha 0.01, or 0.2 while calibrating) and keeps contours above an area threshold. Calibration ends below 5% motion. Above 80% motion it counts as lightning and recalibrates. See `motion/improved_motion.py`.
- **Regions.** Each region is a square 1.35 times the box's longest side, at least model size (320). Tracked-object estimates are clustered first, then motion boxes. A learned 8x8 grid of region sizes per camera adjusts them. Results get per-label NMS. See `video/detect.py`.
- **Detector.** One detector process is shared by all cameras through a queue and shared-memory tensors, with a watchdog that restarts it. The docs say the HD 530 can run one OpenVINO instance at 15–35 ms per inference, about 30–60 inferences/s across all cameras.
- **Tracking.** norfair with a Kalman filter. A track is a false positive until the median of its last 10 scores reaches the threshold. Stationary objects skip re-detection unless motion overlaps them.
- **Review.** Severity is alert (labelled and in required zones) or detection. Each camera has one rolling segment that closes after 30–40 s of inactivity. Reviewed state is stored per user.
- **Recording.** ffmpeg writes 10 s copy-codec MP4s, and each kept segment is remuxed again with faststart. Retention is keyed by severity, with pre/post capture. A segment is judged only once detection has caught up past its end. When less than one hour of expected bandwidth is free, the oldest hour is deleted.
- **Not copied:**
  - multiprocessing with a ZMQ round-trip per region;
  - the remux per segment;
  - Birdseye's mpeg1 encode;
  - Web Push through vendor relays;
  - nginx-vod HLS.

### Moonfire NVR

The deepest source for Falcon's chunked storage (#28).

- **Keys.** `recording.composite_id = stream_id << 32 | seq`. `seq` comes from the per-stream `cum_recordings`, bumped in the same transaction as the insert.
- **Invariant.** Every file has exactly one of: a recording row, a garbage row, or an id at or above the counter. Startup recovery is therefore list-and-delete, and works on S3 as well as on a filesystem.
- **Deletion.** Two phases: the row moves to `garbage`, the file is unlinked, the directory is fsynced, and only then is the garbage row deleted.
- **Sample index.** Two zigzag varints per frame: a duration delta with the key bit, then a size delta with separate key and non-key predictors. About 2–3 bytes per frame.
- **Table layout.** Split by access pattern: a covering index for listings, a separate blob table for indexes, and an integrity table for hashes.
- **Time.** Media time comes from RTP at 90 kHz. Wall time is slewed toward local time by at most 500 ppm. The start is the minimum delay over a recording's frames.
- **Writer.** A dedicated blocking I/O pool per directory. `flush_if_sec` trades seconds of possible loss for fewer commits. A failed fsync abandons the recording.
- **Playback.** Virtual `.mp4` files are assembled from slices of many recordings, with edit lists, `Range` support, and an etag hashed from the segment specs.
- **Gaps.** No analytics, encryption, object storage, HLS, Postgres, time-based retention or per-camera ACL.
- **Design inputs for #28 (not new issues):**
  - the composite key from a counter;
  - the three-way invariant;
  - two-phase garbage;
  - the varint fragment index;
  - the hot/cold table split;
  - wall/media slew;
  - checkpointing per fragment, not per chunk, so a crash loses one fragment rather than 60 s.

### ZoneMinder

- **Monitor settings.** The old `Function` mode was split into separate Capturing, Analysing and Recording fields. Analysis can run on the secondary stream, on keyframes only, on the Y channel only (the docs say about a quarter of the CPU), and under an fps cap.
- **Zones.** Six types: Active, Inclusive, Exclusive, Preclusive (vetoes the frame), Inactive, and Privacy (blacked out at capture). Alarm checks are layered: pixel threshold, then filtered pixels, then blobs. After a whole-frame change, an overload count of frames is ignored.
- **Events.** Store per-frame scores and a `MaxScoreFrameId`. They can be archived, locked and tagged.
- **Filters.** Saved searches that run actions. Purge-when-full is a sample filter and is disabled by default.
- **Pain points:**
  - RGB decode of every frame and a `/dev/shm` ring;
  - expensive `zmaudit` reconciliation;
  - object detection bolted on as an add-on that pulls JPEGs over HTTP;
  - API tokens passed in query strings;
  - three live-streaming backends.

### motionEye and Motion

- **Motion detection.** An adaptive reference frame with noise auto-tune. A despeckle chain (erode, dilate, label) with a blob-size gate. Lightswitch reject. `static_object_time` absorption. A smart mask that learns repetitive motion such as foliage. Minimum consecutive motion frames.
- **Stills and timelapse.** Stills on motion (first or best), interval snapshots, and timelapse built from stills.
- **Recording.** Passthrough recording is available. motionEye's "continuous" mode is emulated motion.
- **Notifications.** Webhooks for event start, event end and file stored, plus camera lost/found hooks.
- **Weak hardware.** Every frame is decoded and JPEG-encoded on the CPU. The Raspberry Pi workaround drops detection entirely. Users report that analysing the substream is the main saving.
- **Not copied:**
  - MJPEG live view;
  - shell hooks;
  - schedules applied by polling the daemon;
  - consumer OAuth uploads.

### Agent DVR and iSpy

- **Licensing.** Agent DVR is closed source. Remote access, mobile apps, AI and push need a subscription and go through ispyconnect relays. iSpy is LGPLv3, but its camera database is copyrighted.
- **Detection.** Simple, object-tracking and trip-wire detectors. It can also use camera-side events (ONVIF, ISAPI, Reolink). AI is offloaded to external servers, with motion pass-through when the AI server is down.
- **Actions.** Trigger, filters and ordered tasks, with templated payloads and a repeat timeout.
- **Profiles.** Home/Away/Night/Disabled as setting snapshots, with sunrise/sunset schedules.
- **Storage.** Size and age limits per location and per camera, whichever is stricter. Locked recordings are never deleted.
- **CPU controls.** A Max CPU cap that lowers frame rates. Keyframe-only decode for grid tiles.

### home_surveillance

- **Capture.** Per-camera capture threads overwrite a single latest frame, so slow analysis drops frames instead of building a backlog.
- **Faces.** Five processing modes. The most efficient runs face detection only on crops of motion blobs.
- **Enrollment.** A detected unknown face can be promoted to a named identity. A closed-set SVM is then retrained synchronously inside the HTTP request, which stalls every camera. Measured accuracy was about 78%.
- **Alerts.** Each rule combines armed state, camera, a person or "unknown", and a confidence threshold, with a 300 s cooldown.
- **Not copied:**
  - the SVM;
  - Haar/HOG full-frame faces;
  - hard-coded credentials;
  - one shared snapshot file;
  - an MJPEG UI.
