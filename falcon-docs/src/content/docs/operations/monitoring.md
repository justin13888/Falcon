---
title: "Monitoring"
status: draft
---

## Probes

On the ops port, 9464, without authentication.

| Path | 200 when | Use it to |
| --- | --- | --- |
| `/livez` | the process responds | restart it |
| `/startupz` | migrations, models and keys are done | wait for a slow start |
| `/readyz` | the database and stores answer, the stores belong to the database, and it runs cameras | take it out of rotation. **Never restart on it** |

`/readyz` names the check that fails. It says nothing about disk space.

## What to alert on

[Alert rules](../concepts/alerts.md#faults) cover these without Prometheus. For
Prometheus, `deploy/dev/prometheus-rules.yaml` has examples to copy, and all
metrics are [listed](../reference/metrics.md).

| Watch | Because |
| --- | --- |
| `falcon_recorder_segments_total` not rising for a camera | nothing is recorded |
| `falcon_storage_disk_available_bytes` low | the disk is filling with something other than footage |
| `falcon_storage_evicted_chunks_total{tier="event"}` rising | event footage is deleted early |
| `falcon_storage_identity_refused` = 1 | a store does not match the database |
| `falcon_replication_lag_seconds` high | the off-site copy is behind |
| `falcon_snapshot_last_success_timestamp_seconds` old | so is the database snapshot |
| `falcon_cluster_cameras_unowned` > 0 | no server records these cameras |
| `falcon_vision_analysis_shed_steps` > 0 | the CPU is too slow for the analysis |
| `falcon_clock_steps_total` rising | footage around each step has a false time; [see](backup.md) |
| `falcon_task_restarts_total` rising | something keeps crashing |

## Health in the API

| | |
| --- | --- |
| `GET /api/system/camera-health` | each camera's bitrate, frame rate, gaps and analysis delay now, and how far its clock is from the server's |
| `GET /api/system/storage-health` | space, footage against each quota, and when it runs out. It reads the whole index: ask every few minutes at most |
| `GET /api/system/health-events` | what went wrong, and when |

### Components

| Component | Degraded when |
| --- | --- |
| `camera:<id>` | the camera cannot be reached, or frames are dropped behind a slow store |
| `cv:camera:<id>` | its video cannot be analysed, or is analysed less often |
| `cv:keyframes:<id>` | analysis misses keyframes |
| `cv:persistence` | detections could not be stored and were dropped |
| `storage:disk`, `storage:quota` | footage is being evicted |
| `storage:writes` | a store refuses footage |
| `storage:identity` | a store does not match the database |
| `storage:replication`, `storage:snapshots` | the off-site copy, or the database snapshot, fails |
| `clock` | the server's clock stepped by half a second or more, up to 10 minutes ago |
| `cluster:leases` | the server cannot renew its cameras |

### Clocks

Footage is stamped with the server's clock, so keep that right with NTP.
Falcon notices a step, not a clock that is steadily wrong: watch the offset
that `chrony` or the node exporter reports. The time a camera draws on its
picture is its own. `clock_offset_seconds` compares the two for cameras that
send RTCP sender reports.

## Logs and traces

Logs go to standard output, filtered by `observability.log_filter`; `RUST_LOG`
is not read. `log_json` makes them JSON. `otlp_endpoint` sends traces, not
metrics.
