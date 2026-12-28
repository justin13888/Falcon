---
title: "Sizing"
status: draft
---

## Disk

Falcon stores what the camera sends, so the camera's bitrate decides:

```
GB per camera per day = Mbit/s × 10.8
```

| Cameras | Bitrate | Kept | Footage |
| --- | --- | --- | --- |
| 1 | 4 Mbit/s | 7 days | 0.3 TB |
| 8 | 4 Mbit/s | 7 days | 2.4 TB |
| 8 | 4 Mbit/s | 30 days | 10.4 TB |

Add 10% for the container format and free space. Use the highest bitrate the
camera is set to, not its average. Each replica needs as much again.

## CPU and memory

**The target is 8 cameras at 1080p, with H.264 substreams at 640x360, all
analysed, on 4 threads of a desktop CPU of 2020 or later, with no GPU.**

Measured with test cameras and the detector the image ships: 55% of the 4
threads, 280 MB of memory, 95% of results within 0.2 s, and no gaps
(`falcon-bench/baselines/2026-12-27-cpu-budget-desktop-12-core.md`). Without
detection it was 14%. Give Falcon 4 threads for 8 cameras, and real scenes with
more movement than the test's may need more.

- **Recording costs little.** Falcon neither decodes nor re-encodes what it
  records.
- **Analysis costs the most.** A low-resolution substream is what saves
  the most, then a lower `detection.analysis_fps`.
- An Intel GPU can run the object, face and sound models:
  `detection.openvino_device = "GPU"`, with an ONNX Runtime that has OpenVINO.
  The image's has not. Video is always decoded on the CPU.
- Event search takes up to 800 MB more memory, and descriptions up to 680 MB.

When the CPU does not suffice, cameras are
[analysed less often](../concepts/analysis.md#when-the-cpu-is-too-slow) and
recording goes on.

## Disks

| Data | Put it on | Setting |
| --- | --- | --- |
| Database | an SSD: small and frequent writes | `database.url` |
| Spool: the last minute of each camera | an SSD, or the footage disk | `storage.spool_dir` |
| Footage | large hard disks: one file per camera and minute | `storage.primary` |

Keep the database apart from the footage. The footage disk is meant to run
nearly full, and a database that cannot write stops recording.

- **Use XFS or ext4.** btrfs and ZFS fragment as footage is written and deleted.
- **Do not use SMR drives.** They slow down badly once their cache is full.
- For storage over the network, use the S3 backend rather than NFS or SMB.
- `mkfs.ext4 -m 0` gives back the 5% it reserves for root.
- On an SD card or eMMC, move all three elsewhere. Nothing else writes to disk.

## Host

- Synchronise the clock (chrony or NTP). Retention and the timeline follow it.
- Allow 65,535 open files or more.
