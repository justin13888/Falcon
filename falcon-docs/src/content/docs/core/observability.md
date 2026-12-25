---
title: "Observability"
status: draft
---

**Owns:** `falcon-core/src/observability.rs` + the workspace metrics catalog
**Related:** [configuration](../configuration.md), [core/errors](errors.md), [api/http](../api/http.md), [storage/redundancy](../storage/redundancy.md), [operations/deployment](../operations/deployment.md)

## Purpose

One initialization point for the three telemetry planes — structured logs
(`tracing`), distributed traces (OTLP export), and Prometheus metrics — so
every component just uses `tracing` macros and `metrics` macros and never
touches exporter machinery. This document also owns the **authoritative
catalog of every metric emitted anywhere in the workspace**: a metric that
is not in the table below either gets added here in the same PR or does not
ship.

## Design

### Initialization

`init(&ObservabilityConfig) -> Result<ObservabilityGuard, ObservabilityError>`
(`falcon-core/src/observability.rs:65-90`) is called exactly once per
process — the `serve` path, **inside the Tokio runtime's context**
(`Runtime::enter`, `falcon-server/src/main.rs:40-46`), because the OTLP
batch exporter spawns its worker onto the ambient runtime (A2). It
composes a `tracing_subscriber::registry()` with:

1. **EnvFilter** built strictly from `observability.log_filter` via
   `EnvFilter::try_new` (`falcon-core/src/observability.rs:111-116`).
   The `RUST_LOG` environment variable is **not** consulted (D2); an
   invalid filter string is a startup error
   (`ObservabilityError::InvalidFilter`).
2. **fmt layer** (`falcon-core/src/observability.rs:118-132`):
   `log_json = true` → line-delimited JSON with targets and thread IDs;
   `false` → compact human format with targets, no thread IDs.
3. **OTLP layer**, only when `otlp_endpoint` is set
   (`falcon-core/src/observability.rs:136-190`): tonic gRPC exporter,
   batch export on the tokio runtime, resource attribute
   `service.name = observability.service_name`. Installing this layer
   **outside a Tokio runtime context is a typed startup error**
   (`ObservabilityError::Otlp`, guarded by `Handle::try_current`,
   `falcon-core/src/observability.rs:151-157`) — never a `tokio::spawn`
   panic. Sampler thresholds: `trace_sample_ratio >= 1.0` → `AlwaysOn`;
   `<= 0.0` → `AlwaysOff`; otherwise `TraceIdRatioBased(ratio)`
   (`falcon-core/src/observability.rs:159-165`).

It then installs the global `metrics-exporter-prometheus` recorder
(`falcon-core/src/observability.rs:82-84`).

`init_minimal(filter: &str)` (`falcon-core/src/observability.rs:94-109`)
serves tests and CLI subcommands (`migrate`,
`falcon-server/src/main.rs:52`): compact fmt layer + Prometheus recorder,
never OTLP — so it stays callable with no runtime at all.

`init_minimal_stderr(filter: &str)` is `init_minimal` with the fmt layer
writing to **stderr**, for subcommands whose stdout is reserved for
machine-readable output — `falcon camera doctor`'s JSON report
([../reference/camera-report-v2.md](../reference/camera-report-v2.md)) pipes cleanly while its
logs stay visible.

### `ObservabilityGuard`

Both constructors return an `ObservabilityGuard`
(`falcon-core/src/observability.rs:35-62`) that must be held for the
process lifetime. Dropping it (or calling the idempotent `shutdown()`)
shuts down the `SdkTracerProvider` it holds when OTLP was installed,
flushing queued spans; when OTLP is off, drop is a no-op.
`metrics_handle()` clones out the `PrometheusHandle`.

### Serving `/metrics`

`MetricsHandle` (`falcon-core/src/observability.rs:192-205`) is an
`Arc`-wrapped `PrometheusHandle` for axum state; `render()` produces the
exposition text. The wiring plugs `guard.metrics_handle()` into `ApiState`
(`falcon-server/src/wiring.rs:256`) and the HTTP layer serves it at
`/metrics` ([api/http](../api/http.md)).

### Workspace metrics catalog

Conventions: names are `falcon_<component>_<what>[_total|_seconds]`;
counters end in `_total`; histograms
record seconds as `f64`. Label values must be low-cardinality: `camera` is
the camera UUID (bounded by config), `backend`/`muxer`/`detector` are
implementation names, `label` is a COCO class, `result` is the enum below.

| Metric | Type | Labels | Emitted from |
|---|---|---|---|
| `falcon_storage_put_total` | counter | `backend`, `result` ∈ {`ok`, `err`, `fallback_ok`} | `falcon-storage/src/redundant.rs` |
| `falcon_storage_put_seconds` | histogram | `backend` | `falcon-storage/src/redundant.rs` |
| `falcon_replication_lag_seconds` | gauge | `target` | `falcon-record/src/replication.rs` (age of the oldest operation the replica is still owed, 0 when caught up, [storage/redundancy](../storage/redundancy.md)) |
| `falcon_replication_pending` | gauge | `target`, `op` ∈ {`copy`, `delete`} | `falcon-record/src/replication.rs` (operations the replica is still owed) |
| `falcon_replication_total` | counter | `target`, `op` ∈ {`copy`, `delete`}, `result` ∈ {`ok`, `held`, `err`, `source_err`, `source_missing`} | `falcon-record/src/replication.rs` (one attempt) |
| `falcon_snapshot_last_success_timestamp_seconds` | gauge | — | `falcon-server/src/backup/schedule.rs` (when the newest database snapshot was taken, [operations/backup-restore](../operations/backup-restore.md)) |
| `falcon_snapshot_failures_total` | counter | — | `falcon-server/src/backup/schedule.rs` |
| `falcon_storage_media_condition_total` | counter | `backend`, `condition` ∈ {`full`, `read_only`} | `falcon-storage/src/backend.rs` (`map_put_err` + `fsync_object` — ENOSPC/EROFS classified on the write path, [storage/interface](../storage/interface.md)) |
| `falcon_storage_fsync_seconds` | histogram | `backend` | `falcon-storage/src/backend.rs` (`fsync_object` — durable fs write sync, [storage/backends](../storage/backends.md) D7) |
| `falcon_storage_identity_refused` | gauge | `store` | `falcon-storage/src/identity/store.rs` (1 while the store does not match the database and is neither written to nor deleted from, [storage/identity](../storage/identity.md)) |
| `falcon_storage_disk_available_bytes` | gauge | `root` | `falcon-storage/src/disk.rs` (`sample_root`) |
| `falcon_storage_disk_used_ratio` | gauge | `root` | `falcon-storage/src/disk.rs` (`sample_root`) |
| `falcon_recorder_frames_recorded_total` | counter | `camera` | `falcon-stream/src/recorder.rs:146` |
| `falcon_recorder_frames_without_motion_total` | counter | `camera` | `falcon-record/src/recorder.rs` (frames the motion gate saw no motion in; every frame is recorded, adr/0044) |
| `falcon_recorder_segment_append_seconds` | histogram | `muxer` | `falcon-record/src/recorder.rs` (`finalize_segment` — one fragment into the open chunk's spool entry, adr/0008) |
| `falcon_recorder_chunk_seal_seconds` | histogram | — | `falcon-record/src/chunking.rs` (upload of a full chunk: the one backend write per chunk) |
| `falcon_recorder_chunks_sealed_total` | counter | `camera` | `falcon-record/src/chunking.rs` |
| `falcon_recorder_late_motion_total` | counter | `camera` | `falcon-record/src/recorder.rs` (`mark_late_motion` — motion analysis confirmed after the gate had answered without it, marked back to its keyframe, adr/0053) |
| `falcon_recorder_queue_dropped_frames_total` | counter | `camera` | `falcon-record/src/pull_queue.rs` (frames the pull dropped because the write queue to a stalled recorder was full; dropping lasts to the next keyframe, #31) |
| `falcon_recovery_chunks_total` | counter | `outcome` ∈ {`sealed`, `deleted`} | `falcon-record/src/recovery.rs` (open chunks reconciled at boot or by the runtime chunk sweep) |
| `falcon_recovery_fragments_dropped_total` | counter | — | `falcon-record/src/recovery.rs` (index rows whose bytes did not survive a crash) |
| `falcon_recovery_chunk_failures_total` | counter | — | `falcon-record/src/recovery.rs` (chunks left open for the next pass) |
| `falcon_chunks_unsealed` | gauge | — | `falcon-record/src/recovery.rs` (open chunks no writer holds that the last pass could not seal) |
| `falcon_recorder_segments_total` | counter | `camera` | `falcon-stream/src/recorder.rs:253` |
| `falcon_recorder_param_rollovers_total` | counter | `camera` | `falcon-stream/src/recorder.rs` (`rollover_recording` — mid-stream SPS/PPS change rolled to a fresh recording, [stream/recording](../stream/recording.md)) |
| `falcon_motion_state_transitions_total` | counter | `camera`, `to` ∈ {`active`, `idle`} | `falcon-stream/src/motion.rs` (`LumaDeltaGate::observe_keyframe` — gate armed / released, [stream/recording](../stream/recording.md) cooldown & hysteresis) |
| `falcon_motion_changed_fraction` | gauge | `camera`, `zone` (the zone's `name`; `"frame"` for a zoneless camera's implicit whole-frame zone) | `falcon-stream/src/motion.rs` (`LumaDeltaGate::observe_keyframe` — per-keyframe changed-pixel fraction per zone, [stream/recording](../stream/recording.md)) |
| `falcon_motion_gate_fail_open_total` | counter | `camera`, `reason` ∈ {`unsupported_codec`, `starvation`, `onvif_feed_lost`} | `falcon-stream/src/motion.rs` (`LumaDeltaGate` fail-open latch — the gate latched permanently open because its analysis feed can never / did never deliver a verdict; the camera records continuously, [stream/recording](../stream/recording.md) D11) and `falcon-stream/src/motion/onvif.rs` (`onvif_feed_lost` — the pull-point subscription a camera gates on stopped delivering; unlike the other two this one **recovers** when the feed returns) |
| `falcon_camera_restarts_total` | counter | `camera` | `falcon-stream/src/supervisor.rs:158` |
| `falcon_task_restarts_total` | counter | `task`, `cause` ∈ {`panic`, `error`, `exit`} | `falcon-core/src/supervise.rs` (`supervise` — a supervised worker or camera-chain task restarted after ending before its stop, adr/0054) |
| `falcon_keyframes_lagged_total` | counter | `camera` (absent on unlabelled broadcasters) | `falcon-stream/src/keyframe.rs` (`subscribe` lag adapter, incremented by the lost count; sustained lag also degrades `cv:keyframes:{id}`, [stream/keyframes](../stream/keyframes.md)) |
| `falcon_ingest_timeouts_total` | counter | `camera`, `phase` ∈ {`describe`, `setup`, `play`, `read`} | `falcon-stream/src/ingest.rs` (`timeout_error` — `[ingest]` timeout expiries, [stream/ingest](../stream/ingest.md)) |
| `falcon_ingest_invalid_frames_total` | counter | `camera` | `falcon-stream/src/ingest.rs` (invalid-frame gate: every skipped malformed access unit, [stream/ingest](../stream/ingest.md)) |
| `falcon_retention_deleted_total` | counter | — | `falcon-record/src/retention.rs` (chunks discarded or past their tier's window, adr/0044) |
| `falcon_retention_activity_deleted_total` | counter | — | `falcon-record/src/retention.rs` (motion-activity rows no footage was stored for, adr/0070) |
| `falcon_retention_plates_deleted_total` | counter | — | `falcon-record/src/retention.rs` (licence plates whose footage is gone, adr/0080) |
| `falcon_retention_tiered_total` | counter | `tier` | `falcon-record/src/retention.rs` (sealed chunks given a retention tier: `continuous`, `event` or `discard`) |
| `falcon_retention_quota_deleted_total` | counter | `camera` | `falcon-record/src/retention.rs` (chunks deleted to bring a camera under `recording.quota_bytes`) |
| `falcon_retention_stills_deleted_total` | counter | `kind` | `falcon-record/src/retention/stills.rs` (still frames nothing keeps any more, adr/0065) |
| `falcon_orphans_deleted_total` | counter | — | `falcon-stream/src/orphan.rs` (orphan sweep collected an unreferenced object, [stream/retention](../stream/retention.md)) |
| `falcon_orphan_sweep_failures_total` | counter | — | `falcon-stream/src/orphan.rs` (pass-level sweep failure; retried next interval) |
| `falcon_storage_eviction_active` | gauge | `limit` ∈ {`disk`, `store_quota`} | `falcon-record/src/retention/eviction.rs` (1 while footage is evicted for that limit, [stream/retention](../stream/retention.md)) |
| `falcon_storage_evict_below_bytes` | gauge | `limit` | `falcon-record/src/retention/eviction.rs` (free bytes below which eviction starts, at the last measured write rate) |
| `falcon_storage_evicted_chunks_total` | counter | `camera`, `tier` ∈ {`pending`, `discard`, `continuous`, `event`} | `falcon-record/src/retention/eviction.rs` (sealed chunks evicted, overriding every recording setting) |
| `falcon_storage_evicted_bytes_total` | counter | `camera` | `falcon-record/src/retention/eviction.rs` |
| `falcon_cv_detect_seconds` | histogram | `detector` | `falcon-cv/src/scheduler.rs:160` |
| `falcon_cv_detection_events_total` | counter | `label` | `falcon-cv/src/scheduler.rs:218` |
| `falcon_cv_face_matches_total` | counter | — | `falcon-cv/src/scheduler.rs:271` |
| `falcon_cv_keyframe_total_seconds` | histogram | — | `falcon-cv/src/scheduler.rs:168` |
| `falcon_cv_keyframes_processed_total` | counter | — | `falcon-cv/src/scheduler.rs:169` |
| `falcon_cv_keyframe_errors_total` | counter | — | `falcon-cv/src/scheduler.rs:146` |
| `falcon_cv_decode_failures_total` | counter | `camera` | `falcon-cv/src/scheduler.rs` (`note_decode_failure` — consecutive failures degrade `cv:camera:{id}`, [cv/pipeline](../cv/pipeline.md)) |
| `falcon_cv_unsupported_codec_keyframes_total` | counter | `camera`, `codec` | `falcon-cv/src/scheduler.rs` (`note_unsupported_codec` — keyframe skipped by the codec gate, backend cannot decode the codec at all; not a decode failure, [cv/pipeline](../cv/pipeline.md) D7) |
| `falcon_vision_motion_lightswitch_resets_total` | counter | `camera` | `falcon-vision/src/analysis/camera.rs` (a lighting change started the motion background over; the camera reports no motion until it is calibrated again, so a steady rate means the scene keeps blinding it, [cv/pipeline](../cv/pipeline.md)) |
| `falcon_vision_analysis_fps` | gauge | `camera` | `falcon-vision/src/analysis/camera.rs` (`report_rate`: frames a second the camera's analysis stream is sampled at now, 0 once its analysis stopped, adr/0062) |
| `falcon_vision_analysis_shed_steps` | gauge | `camera` | `falcon-vision/src/analysis/camera.rs` (`report_rate`: how many times that rate is halved because results come late; above 0 while shedding, [cv/pipeline](../cv/pipeline.md#rate-shedding)) |
| `falcon_vision_stills_total` | counter | `kind` ∈ {`snapshot`, `thumbnail`, `preview`} | `falcon-vision/src/analysis/stills/writer.rs` (still frames stored, adr/0065) |
| `falcon_vision_stills_dropped_total` | counter | `kind` | `falcon-vision/src/analysis/stills.rs` (`dropped`: still frames lost to a full queue or a failed store; a lost preview tile counts as `preview`, [cv/pipeline](../cv/pipeline.md#still-frames)) |
| `falcon_vision_faces_seen_total` | counter | — | `falcon-vision/src/analysis/faces/worker.rs` (people whose face was seen, recognised or not, adr/0074) |
| `falcon_vision_faces_not_kept_total` | counter | — | `falcon-vision/src/analysis/faces/worker.rs` (faces of people not recognised that could not be stored, for want of the master key for example) |
| `falcon_vision_face_worker_restarts_total` | counter | — | `falcon-vision/src/analysis/faces/worker.rs` (a camera's recognition failed and was started again) |
| `falcon_vision_activity_write_failures_total` | counter | — | `falcon-vision/src/analysis/camera.rs` (activity buckets whose write failed and waits for a retry, adr/0070) |
| `falcon_vision_activity_dropped_total` | counter | — | `falcon-vision/src/analysis/camera.rs` (activity buckets lost after 5 minutes of failed writes) |
| `falcon_vision_plate_looks_total` | counter | — | `falcon-vision/src/analysis/plates.rs` (vehicles looked at for a licence plate, adr/0080) |
| `falcon_search_thumbnails_total` | counter | `outcome` ∈ {`embedded`, `undecodable`, `failed`} | `falcon-server/src/event_search.rs` (thumbnails embedded for [event search](../cv/search.md); a `failed` one is retried) |
| `falcon_descriptions_total` | counter | `outcome` ∈ {`described`, `nothing`, `undecodable`, `failed`} | `falcon-server/src/event_descriptions.rs` (thumbnails [described](../cv/descriptions.md); `nothing` had no sentence to keep, and a `failed` one is retried) |
| `falcon_cv_deferred_dropped_total` | counter | `kind` ∈ {`detection`, `face_match`, `face_sighting`, `audio`}, `reason` ∈ {`overflow`, `expired`} | `falcon-cv/src/deferred.rs` (deferred row dropped — data lost; degrades `cv:persistence`) |
| `falcon_cv_deferred_depth` | gauge | — | `falcon-cv/src/deferred.rs` (queue depth, updated on every mutation) |
| `falcon_cv_decode_seconds` | histogram | `backend` | `falcon-cv/src/decoder.rs` (`TimedDecoder` — one keyframe decode call, [cv/pipeline](../cv/pipeline.md)) |
| `falcon_cv_audio_classify_seconds` | histogram | `classifier` | `falcon-cv/src/audio.rs` (one `AudioClassifier::classify` call, [cv/audio](../cv/audio.md)) |
| `falcon_cv_audio_events_total` | counter | `class` ∈ the four pinned classes | `falcon-cv/src/audio.rs` (per emitted post-debounce sound event, [cv/audio](../cv/audio.md)) |
| `falcon_cv_audio_decode_failures_total` | counter | `camera` | `falcon-cv/src/audio.rs` (audio access unit failed to decode to PCM) |
| `falcon_cv_audio_triggers_total` | counter | `camera` | `falcon-cv/src/audio.rs` (motion gate forced open by a sound event — audio-triggered recording activation) |
| `falcon_cv_audio_batch_seconds` | histogram | `scorer` | `falcon-vision/src/audio/batch.rs` (one batched YAMNet run across cameras) |
| `falcon_cv_audio_batch_windows` | histogram | — | `falcon-vision/src/audio/batch.rs` (windows in one batched run) |
| `falcon_cv_audio_batch_failures_total` | counter | — | `falcon-vision/src/audio/batch.rs` (a batched run failed; its buffers emit nothing) |
| `falcon_cv_audio_buffers_shed_total` | counter | — | `falcon-vision/src/audio/batch.rs` (a buffer dropped because its camera had too many pending) |
| `falcon_live_feed_overruns_total` | counter | `camera`, `stream` ∈ {`sub`, `main`} | `falcon-live/src/live/muxer.rs` (a frame found the live muxer's queue full: the live stream drops to its next keyframe, recording is untouched) |
| `falcon_hls_playlist_timeouts_total` | counter | `camera`, `stream` | `falcon-live/src/hls.rs` (a live playlist request answered 503: the camera is not delivering, or a blocking reload's media did not come) |
| `falcon_fragment_cache_requests_total` | counter | `outcome` ∈ {`hit`, `miss`} | `falcon-live/src/cache.rs` (a recorded segment served from memory, or read and decrypted) |
| `falcon_fragment_cache_bytes` | gauge | — | `falcon-live/src/cache.rs` (decrypted footage held; the bound is 64 MiB) |
| `falcon_export_jobs_total` | counter | `outcome` ∈ {`ready`, `no_footage`, `still_recording`, `failed`, `refused`, `cancelled`} | `falcon-live/src/export/queue.rs` (an export job finished, reached footage only the server recording it can read, was refused by a full queue, or was deleted before it finished, adr/0042) |
| `falcon_export_inline_total` | counter | `outcome` ∈ {`scanned`, `reused`, `refused`} | `falcon-live/src/export/queue.rs` (an inline clip was scanned, served from a recent scan of the same range, or refused at the inline scan limit, adr/0042) |
| `falcon_export_skipped_total` | counter | `reason` ∈ {`init`, `malformed`, `deleted`} | `falcon-live/src/export.rs` (`Exporter::scan` — a recording with no readable init, or a fragment that did not parse or was deleted, left out of a clip) |
| `falcon_event_bus_receivers` | gauge | — | `falcon-core/src/event_bus.rs` (`publish`, `subscribe`) |
| `falcon_event_bus_lagged_events_total` | counter | — | `falcon-core/src/event_bus.rs` (`subscribe` stream, incremented by the `lost` count) |
| `falcon_http_requests_total` | counter | `route` (axum `MatchedPath` template, `unmatched` fallback), `status` | `falcon-api/src/routes.rs` (`track_http_metrics`, main bind only) |
| `falcon_http_request_seconds` | histogram | `route` | `falcon-api/src/routes.rs` (`track_http_metrics`) |
| `falcon_auth_failures_total` | counter | `reason` ∈ {`malformed`, `missing_kid`, `unknown_kid`, `unsupported_key`, `bad_signature`, `expired`, `bad_audience`, `bad_issuer`, `missing_claim`, `jwks_unavailable`, `unknown_token`, `disabled_account`, `missing_csrf`}, `transport` ∈ {`http`, `cookie`, `stream_token`} | `falcon-api/src/auth/failure.rs` (every rejected credential, [api/auth](../api/auth.md)) |
| `falcon_db_pool_connections` | gauge | `state` ∈ {`idle`, `active`} | `falcon-db/src/pool.rs` (`sample_metrics`, driven by the `db-pool-metrics` task every 60 s) |
| `falcon_onvif_motion_events_total` | counter | `camera`, `state` ∈ {`start`, `end`} | `falcon-stream/src/motion/onvif.rs` (`OnvifMotionGate::motion` — one per delivered pull-point notification, [stream/recording](../stream/recording.md)) |
| `falcon_onvif_subscription_up` | gauge | `camera` | `falcon-stream/src/motion/onvif.rs` (`OnvifMotionSource::session` — 1 while a pull-point subscription is live, 0 otherwise) |
| `falcon_db_wal_checkpoint_total` | counter | `mode` ∈ {`truncate`}, `result` ∈ {`ok`, `busy`, `err`} | `falcon-db/src/pool.rs` (`checkpoint_truncate`, shutdown only — [db/repositories](../db/repositories.md) D9) |
| `falcon_db_wal_checkpoint_seconds` | histogram | `mode` ∈ {`truncate`} | `falcon-db/src/pool.rs` (`checkpoint_truncate`) |
| `falcon_cluster_replicas` | gauge | — | `falcon-server/src/cluster.rs` (servers sharing the database, as this one last saw it; PostgreSQL only) |
| `falcon_cluster_cameras_unowned` | gauge | — | `falcon-server/src/cluster.rs` (cameras no server records; above 0 for longer than a lease is a fault) |
| `falcon_db_journal_undecodable_total` | counter | — | `falcon-db/src/repositories/journal.rs` (`list_after` — a journaled event this release cannot decode, skipped from the replay) |
| `falcon_alerts_notifications_total` | counter | `source` ∈ {`rule`, `fault`, `test`} | `falcon-alerts/src/engine.rs` (`raise` — a notification recorded and published, [server/alerts](../server/alerts.md)) |
| `falcon_alerts_suppressed_total` | counter | `reason` ∈ {`audience`, `cooldown`, `duplicate`} | `falcon-alerts/src/engine.rs` (a matching rule that stayed silent) |
| `falcon_alerts_evaluation_failures_total` | counter | — | `falcon-alerts/src/engine.rs` (`run`), `falcon-alerts/src/faults.rs` (a review item or fault whose rules could not be read or whose notification could not be recorded; a fault is tried again) |
| `falcon_alerts_lagged_events_total` | counter | — | `falcon-alerts/src/engine.rs` (`run`), `falcon-alerts/src/faults.rs` (bus events the engine or the fault monitor fell behind on and never evaluated) |
| `falcon_alerts_delivery_attempts_total` | counter | `channel` ∈ {`webhook`, `unified_push`}, `result` ∈ {`delivered`, `retry`, `failed`} | `falcon-alerts/src/outbox.rs` (one claimed delivery sent) |

Notes on `result` semantics for `falcon_storage_put_total`: `err` is used
for both a failed primary attempt and a failed synchronous fallback attempt
(distinguished by the `backend` label); `fallback_ok` marks a success on a
fallback. Replicas have the `falcon_replication_*` series instead, whose
`target` is the replica's store location.
Every `falcon_storage_put_seconds` sample measures a single backend
attempt's own latency (a fresh `Instant` per attempt,
[storage/redundancy](../storage/redundancy.md)).

Media conditions get their own counter
(`falcon_storage_media_condition_total`) rather than an `error_kind` label
on `falcon_storage_put_total`: adding a label to only the failure series of
an existing metric family would give the family inconsistent label sets — a
Prometheus anti-pattern.

HTTP metrics label the **route template** (`MatchedPath`), never the raw
URI — raw URIs are unbounded cardinality. For the same reason,
**per-GraphQL-operation metrics are explicitly rejected**: operation names
are client-controlled input, and the `/graphql` row of
`falcon_http_request_seconds` already covers the endpoint's latency.
Deeper GraphQL introspection belongs to tracing, not metrics.

### Camera meters (adr/0060)

`CameraStats` (`falcon-core/src/camera_stats.rs`) holds one meter per
running camera for `GET /api/system/camera-health`
([api/http](../api/http.md)). It is separate from the metrics above:
Prometheus keeps history on the ops listener, a meter answers "right now"
on the main one. The alert engine's `FaultMonitor` reads when each camera
last delivered and stored video from the same meters
([server/alerts](../server/alerts.md#faults)).

| Measurement | Written by | Window |
|---|---|---|
| bitrate, fps | `CameraSupervisor`, as frames are pulled | 10 s |
| gaps, newest footage | `Recorder`, per segment indexed | 24 h |
| decoder lag | `CameraAnalyzer`: arrival to end of decode, queueing included | 1 min |
| inference latency | `CameraAnalyzer`: `InferenceOutcome::latency` | 1 min |
| analysis rate, shed steps | `CameraAnalyzer`, when it starts, changes rate or stops | now |

A write takes a short lock and never awaits, and nothing reads a meter to
decide what to record. `CameraRegistry` starts a meter with a camera's
chain and drops it with the chain, so a settings change resets it and a
reconnect does not.

## Decisions

- **D1 — `metrics` facade + Prometheus pull, OTLP for traces only.**
  Metrics macros are dependency-free at call sites; Prometheus scraping
  needs zero infra (deploy ships `deploy/dev/prometheus.yaml`); traces go OTLP
  because spans without a collector are useless anyway. Rejected: OTLP
  metrics export (forces a collector into the minimal deployment).
- **D2 — Log filter comes from config, not `RUST_LOG`.** The filter is
  `observability.log_filter` (default `"info,falcon=debug"`,
  `falcon-core/src/config.rs:202`), overridable per-environment as
  `FALCON_OBSERVABILITY__LOG_FILTER` — one precedence story shared with
  every other key ([configuration](../configuration.md) D1), instead of a
  second, competing env-var channel. `EnvFilter` is built with `try_new`,
  never `from_default_env`, so `RUST_LOG` is intentionally inert
  (`falcon-core/src/observability.rs:122-127`). The Docker image accordingly
  sets no `RUST_LOG` ([operations/deployment](../operations/deployment.md)).
- **D3 — Guard-based lifecycle.** Tying exporter shutdown to an owned
  value makes span flushing on clean exit automatic and keeps `init`'s
  contract ("call once, hold the result") enforceable by the type system.
- **D4 — Central metrics catalog.** Metric names are cross-system contract
  (dashboards, alerts) but are string literals scattered across crates;
  the table above is the single registry that makes drift reviewable. A PR
  adding/renaming a metric must update this table.

## Assumptions

- **A1** — Single global subscriber and single global metrics recorder per
  process; `init`/`init_minimal` are never called twice (second call fails
  with `ObservabilityError::Subscriber`/`Prometheus`). Tests that need
  tracing use their own scoped subscribers.
- **A2** — A tokio runtime is running when `init` builds the OTLP tonic
  exporter, whose channel spawns its worker onto the runtime. This is **enforced, not
  assumed**: the OTLP branch refuses to install outside a runtime context
  with `ObservabilityError::Otlp` (`observability.rs:151-157`,
  regression-tested in the module's tests), and `serve` provides the
  context by building its runtime before calling `init`
  ([server/runtime](../server/runtime.md)).
- **A3** — Metric label cardinality stays bounded: cameras are units to
  low tens ([architecture](../architecture.md) A1), detection labels are
  the 80 COCO classes.

## Current deviations

None. *(V4 — catalogued-but-not-emitted metrics, the umbrella that D4's
table-first discipline creates — emptied and closed: the
`falcon_auth_failures_total` row landed with the auth-failure telemetry
(S58, [api/auth](../api/auth.md)), the decode rows with S62, and the four
`falcon_cv_audio_*` rows with S68 ([cv/audio](../cv/audio.md)). Number
retired, never reused.)*
