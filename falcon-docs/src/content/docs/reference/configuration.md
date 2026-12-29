---
title: "Configuration"
status: draft
---

Settings live in two places:

| | Holds | Change it with |
| --- | --- | --- |
| The configuration file | what Falcon needs to reach its database: `[server]`, `[observability]`, `[storage]`, `[database]`, `[cluster]`, `[auth]` | an editor and a restart |
| The database | cameras, and `[ingest]`, `[detection]`, `[face]`, `[plates]`, `[search]`, `[descriptions]`, `[audio]` | the web app, the API or `falcon config import`; applied without a restart |

Every key is optional unless marked. An unknown key is an error. Start from
`deploy/falcon.example.toml` and `deploy/cameras.example.toml`.

## How it is loaded

Later wins: built-in defaults, then the file (`--config` or `FALCON_CONFIG`),
then environment variables.

- **Variables** are `FALCON_` and the key, with `__` between levels:
  `FALCON_SERVER__BIND=0.0.0.0:3001`. `FALCON_CONFIG` and `FALCON_MASTER_KEY`
  are not configuration keys. Do not give your own variables the `FALCON_`
  prefix.
- **Changing `kind` or `source`** in a later layer replaces that whole table
  rather than merging into it.
- **Secrets are never in the file.** It names the variable or file that holds
  each one.
- **Durations** are a number of seconds, or a number with one of `ms`, `s`,
  `m`, `h`, `d`. `"1h30m"` is an error.

`falcon config-validate` checks a file without starting the server.

## `[server]`

| Key | Default | Meaning |
| --- | --- | --- |
| `bind` | `"127.0.0.1:3000"` | address of the API, streams and web app. `0.0.0.0` listens on every interface, as a container needs |
| `ops_bind` | `"127.0.0.1:9464"` | address of metrics and probes. No authentication: keep it private |
| `public_origin` | see below | the address users open, such as `https://falcon.example.com`. Playlist URLs are built from it |
| `cors_allow_origins` | `[]` | other origins that may call the API |
| `enable_ui` | `true` | serve the web app at `/ui` |
| `trusted_proxies` | `[]` | CIDRs whose `X-Forwarded-For` is believed ([why](../operations/reverse-proxy.md#client-addresses)) |

**Set `public_origin`.** Without it the server starts only when `bind` names one
address, such as `127.0.0.1:3000`, and uses `http://{bind}`. The default `bind`
is every address, which no browser can open.

## `[observability]`

| Key | Default | Meaning |
| --- | --- | --- |
| `log_filter` | `"info,falcon=debug"` | what is logged, as a `tracing` filter. `RUST_LOG` is not read |
| `log_json` | `false` | one JSON object per line |
| `otlp_endpoint` | unset | OTLP gRPC endpoint for traces |
| `service_name` | `"falcon"` | its `service.name` |
| `trace_sample_ratio` | `1.0` | share of traces sent, 0 to 1 |

## `[storage]`

See [Storage and encryption](../concepts/storage.md).

| Key | Default | Meaning |
| --- | --- | --- |
| `primary` | filesystem at `data/segments` | the footage store |
| `fallbacks` | `[]` | stores tried in order when the primary fails |
| `replicas` | `[]` | off-site copies |
| `fallback_budget` | `10s` | time for the primary and all fallbacks |
| `chunk_duration` | `60s` | video in one stored file, `2s` to `5m` |
| `spool_dir` | `data/spool` | local directory for unfinished chunks |
| `fsync_on_write` | `true` | sync each file to disk; `false` spares flash, and a power cut may lose stored footage |
| `disk_evict_enabled` | `true` | delete the oldest footage when the disk fills up |
| `evict_horizon` | `1h` | how much recording time to keep free. `0s`: only `disk_min_free_bytes` |
| `disk_min_free_bytes` | 1 GiB | free space to keep at least |
| `disk_evict_hysteresis_bytes` | 512 MiB | how far past that point to go on deleting |
| `store_quota_bytes` | `0`, none | most footage of all cameras together, for object storage. Still frames, snapshots and replicas do not count |
| `orphan_sweep_enabled` | `true` | delete stored footage the database does not know |
| `orphan_grace` | `1h` | never younger than this |
| `orphan_sweep_interval` | `6h` | time between passes |
| `orphan_max_delete_per_sweep` | `100` | most deletions in a pass |

A store is one of:

| `kind` | Keys |
| --- | --- |
| `filesystem` | `root` |
| `s3` | `bucket`, `region`, `prefix`, `endpoint`, `access_key_id`, `secret_key_env` (the variable holding the secret key) |
| `memory` | none; for tests |

`[storage.snapshots]`, taken of a SQLite database while a replica is configured:

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | needs a master key, even with encryption off |
| `interval` | `1h` | at least `1m` |
| `keep` | `24` | at least 1 |

`[storage.encryption]`:

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | encrypt footage. The server does not start when the key cannot be read |
| `key_vault.source` | `"env"` | `env` or `file` |
| `key_vault.var` | `"FALCON_MASTER_KEY"` | for `env`: the variable with the base64 key |
| `key_vault.path` | | for `file`: a file of exactly 32 bytes |

## `[database]`

| Key | Default | Meaning |
| --- | --- | --- |
| `url` | `"sqlite://data/falcon.sqlite?mode=rwc"` | `sqlite:` for one server, in a directory that exists; `postgres://user:password@host/db` for one or more |
| `max_connections` | `16` | 1 to 256 |
| `auto_migrate` | `true` | migrate at startup; else run `falcon migrate` |
| `wal_autocheckpoint_pages` | `1000` | SQLite: lower restarts faster after a crash, higher spares flash. `0` turns it off |
| `journal_size_limit_bytes` | 64 MiB | SQLite: size the write-ahead log is cut back to |
| `checkpoint_on_shutdown` | `true` | SQLite: empty that log at shutdown |

## `[cluster]`

For [several servers on one PostgreSQL database](../concepts/high-availability.md).

| Key | Default | Meaning |
| --- | --- | --- |
| `replicas` | `1` | how many servers there are. Only checked: must be 1 with SQLite |
| `lease_ttl` | `15s` | how long a lost server's cameras stay unrecorded at most, `3s` to `5m`. The same on every server |
| `advertise_host` | unset | host name or address, without a port, where the others reach this one |

## `[auth]`

See [Accounts and access](../operations/accounts.md).

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` works only in builds with the `dev-noauth` feature |
| `local_accounts` | `true` | `false` leaves OIDC as the only way in |
| `session_ttl` | `30d` | how long a sign-in lasts |
| `oidc_session_ttl` | `24h` | how long one through OIDC lasts |
| `login_max_failures` | `5` | failures before a user name or address is locked out |
| `login_window` | `15m` | the time they are counted over |
| `issuer` | unset | the OIDC provider. Needs `client_id` or `audience` |
| `client_id` | unset | the client Falcon signs people in as. Needs one of the next two |
| `client_key` | unset | its Ed25519 key in PKCS#8, as PEM or base64: `{ source = "file", path = "…" }`, or `{ source = "env", var = "…" }` |
| `client_secret` | unset | its secret, from the same sources, for a provider that takes no key |
| `audience` | `client_id` | `aud` of the provider's tokens the API accepts as bearer tokens |
| `roles_claim` | `"roles"` | token claim with `viewer`, `operator` or `admin` |
| `jwks_cache_ttl` | `10m` | how long the issuer's keys are kept |
| `clock_skew` | `30s` | clock difference allowed with the issuer |
| `browser_client_id` | unset | no longer used; accepted with a warning, and to be removed |

## Import: runtime settings and cameras

`falcon config import FILE` writes the sections below into the database.

- A section in the file replaces the stored one; an absent one is left alone.
- A camera is created, or updated when its `id` exists. The label only names it
  in errors.
- Two cameras with one name are refused, in the file or with one in the database.
  Cameras of a file may trade names.
- The whole file is checked before anything is written. A running server applies it
  within 10 s.
- Sections of the configuration file are ignored, so an old single file imports
  as it is.

In the API the same keys are at `/api/settings`, with durations as
`*_seconds`. A write names the revision it read, and is refused with 409 when
somebody else wrote first. Settings that do not start (a model that does not
load) are rolled back and refused with 422.

## `[ingest]`

| Key | Default | Meaning |
| --- | --- | --- |
| `connect_timeout` | `10s` | for each step of connecting |
| `read_timeout` | `30s` | time without video before reconnecting |
| `max_consecutive_invalid_frames` | `30` | malformed frames before reconnecting |

None may be 0.

## `[detection]`

See [Analysis](../concepts/analysis.md).

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | `true` | | detect objects |
| `analysis_fps` | `5.0` | 0.5 to 30 | frames a second analysed |
| `analysis_lag_threshold` | `1s` | 100ms to 10s | later than this, a camera is analysed less often |
| `analysis_fps_floor` | `1.0` | 0.5 to 30 | but never less than this |
| `confidence_threshold` | `0.45` | 0 to 1 | median confidence an object needs to be reported |
| `event_debounce` | `10s` | | time between reports of the same label on a camera |
| `review_gap` | `30s` | 1s or more | how long a review item waits for more |
| `model_path` | `"models/yolo11n.onnx"` | | YOLO11 or YOLOv8 model in ONNX |
| `model_sha256` | unset | | its digest, checked at startup |
| `input_size` | `320` | 160 to 1280, by 32 | side of the model's input in pixels |
| `execution_provider` | `"auto"` | `auto`, `openvino`, `cpu` | `auto`: OpenVINO where the ONNX Runtime has it |
| `openvino_device` | `"AUTO"` | | `CPU`, `GPU` or `AUTO` |
| `inference_threads` | `0` | up to 256 | cores to use; `0`: all but one |
| `max_batch` | `4` | 1 to 32 | regions in one run of the model |
| `max_regions_per_frame` | `3` | 1 to 16 | regions of a frame looked at |
| `motion_frame_height` | `100` | 50 to 720 | rows a frame is reduced to before looking for motion. More finds smaller things, and more noise |
| `motion_contrast_normalization` | `true` | | ask for more change in scenes of high contrast |
| `motion_calibration` | `1s` | up to 60s | time to learn the background, without reporting motion |
| `motion_lightswitch_fraction` | `0.6` | 0.1 to 1 | share of the frame that must change at once to count as lighting |
| `motion_static_time` | `10s` | 1s to 1h | after this, what stays put is background |
| `motion_min_frames` | `2` | 1 to 30 | frames in a row with motion before looking for objects |
| `decode_failure_threshold` | `10` | | failures in a row before the camera's analysis is reported unhealthy; `0`: never |
| `write_retry_capacity` | `512` | | results kept while the database cannot be written |
| `write_retry_max_age` | `5m` | | and for how long |

`execution_provider`, `openvino_device` and `inference_threads` also apply to
the face models and to [YAMNet](#audio). Licence plates, event search and event
descriptions always run on the CPU, on one thread each.

## `[face]`

See [Faces](../concepts/recognition.md#faces).

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | `true` | | recognise faces, once the models are installed |
| `detector_model_path` | `"models/scrfd-500m.onnx"` | | finds faces |
| `embedder_model_path` | `"models/arcface-mbf.onnx"` | | tells them apart |
| `detector_model_sha256`, `embedder_model_sha256` | unset | | their digests |
| `detector_confidence` | `0.5` | 0 to 1 | needed to find a face |
| `recognition_confidence` | `0.65` | 0 to 1 | needed to try to name it |
| `min_face_size` | `40` | up to 1000 | smallest face in pixels |
| `min_sharpness` | `30.0` | 0 or more | blurrier faces are not used |
| `match_threshold` | `0.55` | 0 to 1 | likeness needed for a name |
| `match_margin` | `0.1` | 0 to 1 | lead needed over the next person |
| `unknown_threshold` | `0.3` | 0 to 1 | below this for everybody, a face is `unknown` |
| `match_frames` | `3` | 1 to 20 | frames that must agree |
| `memory_enabled` | `false` | | keep unrecognised faces to enroll from. Needs the master key |
| `memory_retention` | `7d` | 1h to 90d | for how long |
| `memory_max_faces` | `500` | 1 to 1000 | and how many |

## `[plates]`

See [Licence plates](../concepts/recognition.md#licence-plates).

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | `false` | | read plates of tracked vehicles |
| `detector_model_path` | `"models/plate-detector.onnx"` | | finds the plate |
| `reader_model_path` | `"models/plate-reader.onnx"` | | reads it |
| `detector_model_sha256`, `reader_model_sha256` | unset | | their digests |
| `min_confidence` | `0.9` | 0 to 1 | needed for every character |
| `match_frames` | `3` | 1 to 20 | reads that must agree |

## `[search]`

See [Event search](../concepts/recognition.md#event-search).

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | make events searchable in words |
| `image_model_path` | `"models/clip-image.onnx"` | reads thumbnails. Another model reads all of them again |
| `text_model_path` | `"models/clip-text.onnx"` | reads the query; from the same CLIP |
| `vocabulary_path` | `"models/clip-vocabulary.txt"` | its vocabulary |
| `image_model_sha256`, `text_model_sha256`, `vocabulary_sha256` | unset | their digests |

## `[descriptions]`

**Experimental.** See [Event descriptions](../concepts/recognition.md#event-descriptions).

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | write a sentence about each review item |
| `vision_model_path` | `"models/smolvlm-vision.onnx"` | sees the picture |
| `embeddings_model_path` | `"models/smolvlm-embeddings.onnx"` | prepares the decoder's input |
| `decoder_model_path` | `"models/smolvlm-decoder.onnx"` | writes |
| `vocabulary_path` | `"models/smolvlm-vocabulary.json"` | their vocabulary |
| `vision_model_sha256`, `embeddings_model_sha256`, `decoder_model_sha256`, `vocabulary_sha256` | unset | their digests |

## `[audio]`

See [Sounds](../concepts/analysis.md#sounds).

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | `false` | | record sound and classify it |
| `model_path` | `"models/yamnet.onnx"` | | YAMNet in ONNX |
| `model_sha256` | unset | | its digest |
| `confidence_threshold` | `0.60` | 0 to 1 | needed to report a sound |
| `event_debounce` | `30s` | | time between reports of the same class on a camera |
| `trigger_recording` | `true` | | a sound counts as motion |
| `trigger_classes` | `["sharp_sound", "alarm", "glass_break"]` | also `speech` | which ones do |
| `trigger_cooldown` | `30s` | | for how long |
| `max_batch` | `9` | 1 to 64 | windows of 0.96 s in one run of the model |

## `[cameras.<label>]`

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `id` | required | UUID | identifies the camera |
| `name` | required | | shown name, which no other camera has. `Door` and `door` are two names |
| `url` | required | `rtsp`, `synthetic` | main stream, recorded. No password in it |
| `substream_url` | unset | `rtsp`, `synthetic` | small H.264 stream, analysed |
| `username`, `password_env` | unset | | credentials, and the variable the import reads the password from |
| `transport` | `tcp` | `tcp`, `udp` | how RTP is carried |
| `onvif_url` | unset | `http`, `https` | ONVIF service, usually `http://<host>/onvif/device_service` |
| `onvif_events` | `false` | | listen to the camera's own motion events |
| `motion_source` | `luma` | `luma`, `onvif`, `both` | what starts analysis: Falcon's motion detection, the camera's events, or either. The last two need `onvif_events` |
| `onvif_motion_hold_seconds` | `5.0` | up to 3600 | analysis goes on this long after the camera's motion ends |
| `onvif_max_alarm_seconds` | `300.0` | up to 86400 | an alarm that never ends stops counting after this; `0`: never |
| `segment_duration_seconds` | `2.0` | 1 to 60 | target length of a segment |
| `llhls` | `true` | | Low-Latency HLS for live view |
| `part_duration_seconds` | `0.5` | 0.1 to 4 | its parts. Live view is about three behind the camera |
| `motion_sensitivity` | `0.02` | above 0, to 1 | share of a zone that must change |
| `motion_luma_threshold` | `12` | 1 to 255 | brightness change that counts |
| `motion_cooldown_seconds` | `10.0` | up to 3600 | how long motion must be absent to be over |
| `detection_enabled`, `face_enabled` | `true` | | analyse this camera; recognise faces on it |
| `talkback_enabled` | `false` | | allow [talk-back](../concepts/live-view.md#talk-back) |

`[cameras.<label>.recording]` ([what the modes keep](../concepts/recording.md#modes)):

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `mode` | `continuous` | `continuous`, `motion`, `events` | what is kept |
| `continuous_days` | `7` | up to 3650 | how long; `0`: forever |
| `event_days` | `30` | up to 3650 | the same, for footage of review items |
| `quota_bytes` | `0`, none | | most footage of this camera |
| `pre_roll_seconds`, `post_roll_seconds` | `10` | up to 300 | kept around motion and review items |
| `schedule.utc_offset` | `+00:00` | up to ±18:00 | offset the windows are read in. Does not follow daylight saving time |
| `schedule.windows` | `[]` | | each has `days` (`monday` to `sunday`), `start` and `end` (`HH:MM`, or `24:00`) and `mode`. They may not overlap; split one that crosses midnight |

`[[cameras.<label>.zones]]` and `[[cameras.<label>.masks]]`:

| Key | Default | Meaning |
| --- | --- | --- |
| `name` | required | unique within the camera |
| `polygon` | required | three or more `[x, y]` points from 0 to 1. One too small to cover a pixel is an error |
| `sensitivity` | `motion_sensitivity` | zones: share that must change |
| `objects` | `[]`, all | zones: labels that make an alert |
| `min_area` | `0.0` | zones: smallest object, as a share of the frame |
| `loitering_seconds` | `0.0` | zones: how long an object must stay |

`synthetic://` is a built-in test camera:
`synthetic://cam?fps=30&keyframe_every=30`, with `fps` from 1 to 240 and
`keyframe_every` from 1 to 3600 frames.
