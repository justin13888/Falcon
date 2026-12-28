---
title: "Metrics"
status: draft
---

Prometheus metrics at `/metrics` on the ops port, 9464. Durations are in
seconds. Histograms are exposed as summaries with quantiles. What to alert on
is in [Monitoring](../operations/monitoring.md).

## Cameras and recording

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_recorder_segments_total` | counter | `camera` | segments recorded |
| `falcon_recorder_frames_recorded_total` | counter | `camera` | frames recorded |
| `falcon_recorder_frames_without_motion_total` | counter | `camera` | recorded frames that had no motion |
| `falcon_recorder_queue_dropped_frames_total` | counter | `camera` | frames lost because writing stalled |
| `falcon_recorder_late_motion_total` | counter | `camera` | motion confirmed late, and marked on footage already written |
| `falcon_recorder_param_rollovers_total` | counter | `camera` | new recordings begun because the camera changed format |
| `falcon_recorder_segment_append_seconds` | histogram | `muxer` | writing a segment to the spool |
| `falcon_recorder_chunk_seal_seconds` | histogram | | storing a full chunk |
| `falcon_recorder_chunks_sealed_total` | counter | `camera` | chunks stored |
| `falcon_chunks_unsealed` | gauge | | chunks waiting for a store that failed |
| `falcon_recovery_chunks_total` | counter | `outcome` | chunks repaired after a crash: `sealed` or `deleted` |
| `falcon_recovery_fragments_dropped_total` | counter | | segments a crash lost |
| `falcon_recovery_chunk_failures_total` | counter | | chunks that could not be repaired yet |
| `falcon_camera_restarts_total` | counter | `camera` | reconnects |
| `falcon_clock_steps_total` | counter | `direction` | steps of the server's clock: `back` or `forward` |
| `falcon_task_restarts_total` | counter | `task`, `cause` | tasks restarted: `panic`, `error` or `exit` |
| `falcon_ingest_timeouts_total` | counter | `camera`, `phase` | RTSP timeouts: `describe`, `setup`, `play`, `read` |
| `falcon_ingest_invalid_frames_total` | counter | `camera` | malformed frames skipped |
| `falcon_ingest_substream_reconnects_total` | counter | `camera` | substream reconnects |
| `falcon_keyframes_lagged_total` | counter | `camera` | keyframes a reader such as analysis missed |

## Motion

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_motion_state_transitions_total` | counter | `camera`, `to` | changes to `active` or `idle` |
| `falcon_motion_changed_fraction` | gauge | `camera`, `zone` | share of the zone that changed; `frame` without zones |
| `falcon_motion_gate_fail_open_total` | counter | `camera`, `reason` | motion could not be judged, so all counts as motion: `unsupported_codec`, `starvation`, `onvif_feed_lost` |
| `falcon_onvif_subscription_up` | gauge | `camera` | 1 while subscribed to the camera's events |
| `falcon_onvif_motion_events_total` | counter | `camera`, `state` | the camera's motion events: `start` or `end` |
| `falcon_onvif_silent_subscriptions_total` | counter | `camera` | subscriptions that delivered nothing |

## Storage

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_storage_put_total` | counter | `backend`, `result` | writes: `ok`, `err`, or `fallback_ok` |
| `falcon_storage_put_seconds` | histogram | `backend` | a write |
| `falcon_storage_fsync_seconds` | histogram | `backend` | syncing a write to disk |
| `falcon_storage_media_condition_total` | counter | `backend`, `condition` | writes refused by a `full` or `read_only` disk |
| `falcon_storage_identity_refused` | gauge | `store` | 1 while the store does not match the database |
| `falcon_storage_disk_available_bytes` | gauge | `root` | free space |
| `falcon_storage_disk_used_ratio` | gauge | `root` | used share |
| `falcon_storage_eviction_active` | gauge | `limit` | 1 while evicting for `disk` or `store_quota` |
| `falcon_storage_evict_below_bytes` | gauge | `limit` | free space below which eviction starts |
| `falcon_storage_evicted_chunks_total` | counter | `camera`, `tier` | chunks evicted: `pending`, `discard`, `continuous`, `event` |
| `falcon_storage_evicted_bytes_total` | counter | `camera` | bytes evicted |
| `falcon_replication_lag_seconds` | gauge | `target` | age of the oldest thing the replica is owed |
| `falcon_replication_pending` | gauge | `target`, `op` | what it is owed: `copy`, `delete` |
| `falcon_replication_total` | counter | `target`, `op`, `result` | attempts: `ok`, `held`, `err`, `source_err`, `source_missing` |
| `falcon_snapshot_last_success_timestamp_seconds` | gauge | | time of the newest database snapshot |
| `falcon_snapshot_failures_total` | counter | | failed snapshots |

## Retention

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_retention_tiered_total` | counter | `tier` | chunks given a tier |
| `falcon_retention_deleted_total` | counter | | chunks deleted for age, or discarded |
| `falcon_retention_quota_deleted_total` | counter | `camera` | chunks deleted for the camera's quota |
| `falcon_retention_stills_deleted_total` | counter | `kind` | still frames deleted |
| `falcon_retention_plates_deleted_total` | counter | | plates deleted with their footage |
| `falcon_retention_activity_deleted_total` | counter | | motion activity deleted with its footage |
| `falcon_orphans_deleted_total` | counter | | stored objects the database did not know |
| `falcon_orphan_sweep_failures_total` | counter | | failed passes looking for them |

## Analysis

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_vision_analysis_fps` | gauge | `camera` | frames a second analysed now, 0 while the camera is not analysed |
| `falcon_vision_analysis_shed_steps` | gauge | `camera` | times that rate is halved because results are late |
| `falcon_vision_analysis_lag_seconds` | histogram | | from a frame's arrival to its result |
| `falcon_vision_frames_analysed_total` | counter | | frames analysed |
| `falcon_vision_frames_shed_total` | counter | | frames skipped for want of time |
| `falcon_vision_access_units_dropped_total` | counter | | encoded frames dropped before decoding |
| `falcon_vision_motion_lightswitch_resets_total` | counter | `camera` | lighting changes that restarted motion detection |
| `falcon_vision_inference_seconds` | histogram | `detector` | one detector run |
| `falcon_vision_inference_batch_size` | histogram | | regions in it |
| `falcon_vision_inference_latency_seconds` | histogram | | from asking for a frame's objects to having them |
| `falcon_vision_inference_regions_total` | counter | | regions looked at |
| `falcon_vision_inference_failures_total` | counter | | failed detector runs |
| `falcon_vision_inference_superseded_total` | counter | | requests replaced by a newer frame's |
| `falcon_vision_detections_debounced_total` | counter | | repeated detections not reported |
| `falcon_cv_detection_events_total` | counter | `label` | detections reported |
| `falcon_vision_review_items_total` | counter | `severity` | review items closed |
| `falcon_vision_review_items_reclosed_total` | counter | | review items closed late, after a lost write |
| `falcon_vision_review_write_failures_total` | counter | | failed writes, retried |
| `falcon_vision_stills_total` | counter | `kind` | still frames stored: `snapshot`, `thumbnail`, `preview` |
| `falcon_vision_stills_dropped_total` | counter | `kind` | still frames lost |
| `falcon_vision_activity_write_failures_total` | counter | | failed writes of motion activity, retried |
| `falcon_vision_activity_dropped_total` | counter | | motion activity lost |
| `falcon_cv_decode_seconds` | histogram | `backend` | decoding a keyframe to judge motion for recording |
| `falcon_cv_decode_failures_total` | counter | `camera` | frames that did not decode, for analysis or to judge motion for recording |
| `falcon_cv_unsupported_codec_keyframes_total` | counter | `camera`, `codec` | keyframes whose motion could not be judged for recording, for their codec |
| `falcon_cv_deferred_depth` | gauge | | results waiting for the database |
| `falcon_cv_deferred_dropped_total` | counter | `kind`, `reason` | results lost: `overflow` or `expired` |

## Recognition and sound

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_vision_faces_seen_total` | counter | | people whose face was seen |
| `falcon_cv_face_matches_total` | counter | | faces recognised |
| `falcon_vision_faces_not_kept_total` | counter | | unrecognised faces that could not be stored |
| `falcon_vision_face_worker_restarts_total` | counter | | restarts of face recognition |
| `falcon_vision_plate_looks_total` | counter | | vehicles looked at for a plate |
| `falcon_search_thumbnails_total` | counter | `outcome` | thumbnails made searchable: `embedded`, `undecodable`, `failed` |
| `falcon_descriptions_total` | counter | `outcome` | thumbnails described: `described`, `nothing`, `undecodable`, `failed` |
| `falcon_cv_audio_events_total` | counter | `class` | sounds reported |
| `falcon_cv_audio_triggers_total` | counter | `camera` | sounds that counted as motion |
| `falcon_cv_audio_classify_seconds` | histogram | `classifier` | classifying a buffer |
| `falcon_cv_audio_decode_failures_total` | counter | `camera` | sound that did not decode |
| `falcon_cv_audio_batch_seconds` | histogram | `scorer` | one model run |
| `falcon_cv_audio_batch_windows` | histogram | | windows in it |
| `falcon_cv_audio_batch_failures_total` | counter | | failed model runs |
| `falcon_cv_audio_buffers_shed_total` | counter | | sound skipped for want of time |

## Live view, playback and export

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_live_feed_overruns_total` | counter | `camera`, `stream` | live view fell behind, and skipped to the next keyframe |
| `falcon_hls_playlist_timeouts_total` | counter | `camera`, `stream` | live playlists answered 503 |
| `falcon_fragment_cache_requests_total` | counter | `outcome` | recorded segments read: `hit` or `miss` |
| `falcon_fragment_cache_bytes` | gauge | | footage held in memory, 64 MiB at most |
| `falcon_export_jobs_total` | counter | `outcome` | jobs: `ready`, `no_footage`, `still_recording`, `failed`, `refused`, `cancelled` |
| `falcon_export_inline_total` | counter | `outcome` | clips: `scanned`, `reused`, `refused` |
| `falcon_export_skipped_total` | counter | `reason` | footage left out of an export: `init`, `malformed`, `deleted` |

## API, events and alerts

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_http_requests_total` | counter | `route`, `status` | requests |
| `falcon_http_request_seconds` | histogram | `route` | a request |
| `falcon_auth_failures_total` | counter | `reason`, `transport` | rejected credentials |
| `falcon_event_bus_receivers` | gauge | | subscribers inside the server |
| `falcon_event_bus_lagged_events_total` | counter | | events a slow subscriber missed |
| `falcon_event_journal_dropped_total` | counter | `reason` | events missing from the journal: `lagged`, `append_failed` |
| `falcon_alerts_notifications_total` | counter | `source` | notifications from a `rule`, `fault` or `test` |
| `falcon_alerts_suppressed_total` | counter | `reason` | matching rules that stayed silent: `audience`, `cooldown`, `duplicate` |
| `falcon_alerts_delivery_attempts_total` | counter | `channel`, `result` | deliveries: `delivered`, `retry`, `failed`, or `gone` when a browser has unsubscribed |
| `falcon_alerts_evaluation_failures_total` | counter | | events whose rules could not be evaluated |
| `falcon_alerts_lagged_events_total` | counter | | events alerts never saw |

## Database and cluster

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `falcon_db_pool_connections` | gauge | `state` | connections: `idle` or `active` |
| `falcon_db_wal_checkpoint_total` | counter | `mode`, `result` | SQLite checkpoints at shutdown: `ok`, `busy`, `err` |
| `falcon_db_wal_checkpoint_seconds` | histogram | `mode` | such a checkpoint |
| `falcon_db_journal_undecodable_total` | counter | | stored events this version cannot read |
| `falcon_cluster_replicas` | gauge | | servers sharing the database |
| `falcon_cluster_cameras_unowned` | gauge | | cameras no server records |
