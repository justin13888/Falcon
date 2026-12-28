---
title: "Recording and retention"
status: draft
---

Falcon writes the camera's own video, unchanged, from its first keyframe on;
**what differs between modes is what is kept**.

## From camera to disk

1. Video is cut into **segments** of about 2 s, at keyframes. A camera that
   sends none for 8 s is cut anyway.
2. Segments are appended to a **chunk** on the local disk
   (`storage.spool_dir`). After 60 s it is sealed and stored whole.
3. The database records the segment before anyone is told of it.

After a crash or power cut, the next start keeps what reached the disk of each
open chunk. See [what a failure costs](../operations/backup.md#what-a-failure-costs).
A recording cut short this way ends as `failed`, at the end of its last segment:
when its server is back or, beside other servers, within about a minute of its
lease ending.

A new recording starts at each reconnect, and when the camera changes its
format. Falcon usually connects between two keyframes, and video from before
the first one cannot be shown, so the recording starts at that keyframe, sound
included. A camera that sends none for 8 s is recorded from its first frame,
and may show nothing until a keyframe comes. Recordings from before this rule
play as they did: their first segment can be listed up to a keyframe interval
longer than what it shows.

## Modes

Set on the camera's page, or with `PUT /api/cameras/{id}/recording`.

| Mode | Keeps |
| --- | --- |
| `continuous` | everything |
| `motion` | chunks with motion, with 10 s before and after |
| `events` | only chunks that overlap a [review item](analysis.md#review-items) |

A weekly **schedule** can switch the mode. Its windows are in a fixed UTC
offset: they do not follow daylight saving time.

Ten minutes after a chunk ends, it gets a tier:

| Tier | Kept for |
| --- | --- |
| event: overlaps a review item, unless marked a false positive | the longer of `event_days` (30) and `continuous_days` |
| continuous: the mode keeps it | `continuous_days` (7) |
| discard | deleted at the next pass |

`0` days is forever. `quota_bytes` caps one camera: over it, the oldest
footage goes first, event footage last.

**A camera with no recording settings records continuously and keeps footage
forever.** That is every camera added through the API or the web app until you
set them. One from `falcon config import` gets the defaults above.

## When the disk fills up

Falcon keeps room to go on recording: with less than an hour of writing left
(`storage.evict_horizon`), it deletes the oldest footage of any camera, event
footage last, **whatever the retention settings say**. It is loud about it:
the `storage:disk` health component, the `footage_evicted`
[alert trigger](alerts.md#faults) and `falcon_storage_evicted_chunks_total`.

Object storage reports no free space. Set `storage.store_quota_bytes` for the
same protection there.

## Holds

A hold keeps footage from every kind of deletion until it is released: on a
review item, or on a time range of a camera. It needs `operate`.

Held footage counts towards the camera's quota. A camera with a hold cannot be
deleted.

## What was deleted, and why

`GET /api/cameras/{id}/footage-deletions` lists what retention, quotas and a
full disk deleted, by hour of footage: `discarded`, `expired`, `quota` or
`evicted`. A gap that the timeline shows and this does not was never recorded,
or was lost with a disk.

## Export

| | Range | |
| --- | --- | --- |
| Clip | 10 minutes | downloads at once |
| Export job | 6 hours | queued; the file can be fetched for an hour, and is lost when its server restarts |
| Timelapse | 6 hours | a job made from keyframes |

Exports are MP4, cut at the nearest keyframes, with gaps closed up. The audit
log (`GET /api/audit-log`) has who made or downloaded one, of which camera and
range. Watching is not logged.

### Signed exports

An export job's file has a signed manifest: its SHA-256, the camera, the range,
what the file holds, the gaps, and any step of the server's clock in that time.

```bash
falcon export key                                # once, and keep it elsewhere
falcon export verify front.mp4 --key KEY
```

- It shows that the server with this key made the file, and that nobody changed
  it since. It does not show that the camera or the server's clock told the
  truth, and nothing here binds whoever runs the server.
- Get the key ahead of time and by another way than the file. A forger can sign
  with a key of their own, and `verify` can only tell by the key you give it.
- Falcon makes the key once and keeps it in the database, sealed under the
  master key. Without a master key, exports work but are not signed.
- Clips that download at once have no manifest.
