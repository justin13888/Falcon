---
title: "Configuration"
status: draft
---

**Owns:** `falcon-core/src/config.rs`, `falcon-core/src/config/settings.rs`, `falcon-core/src/zones.rs`, `deploy/falcon.example.toml`, `deploy/cameras.example.toml`
**Related:** [architecture](architecture.md), [core/errors](core/errors.md), [storage/encryption](storage/encryption.md), [api/auth](api/auth.md), [api/http](api/http.md), [server/wiring](server/wiring.md), [server/runtime](server/runtime.md), [cv/pipeline](cv/pipeline.md), [cv/audio](cv/audio.md), [stream/recording](stream/recording.md)

## Purpose

Configuration comes in two parts ([ADR 0046](/developer/decisions/0046-runtime-configuration-in-the-database/)):

- **Bootstrap** (`FalconConfig`): what the process needs before it can
  read its database — `[server]`, `[observability]`, `[storage]` with its
  key vault, `[database]` and `[auth]`. Loaded once at startup from a TOML
  file and `FALCON_*` variables; changing it means a restart.
- **Runtime** (in the database): the global settings document
  (`RuntimeSettings`: `[ingest]`, `[detection]`, `[face]`, `[audio]`) and
  every camera (`CameraSettings`, zones, masks, sealed credentials). Edited
  through `/api/settings` and `/api/cameras` and applied without a
  restart; seeded or migrated from a file with `falcon config import`.

This document is the complete key reference — sections, defaults,
validation rules, and the duration string format. The runtime sections keep
their file shape because that is the import format; the API carries the
same fields with durations as `*_seconds` numbers.

## Design

### Loading and precedence

`FalconConfig::load(path)` (`falcon-core/src/config.rs:58`) layers three
figment sources, later wins:

1. Built-in defaults (`Serialized::defaults(FalconConfig::default())`,
   `falcon-core/src/config.rs:53`).
2. The TOML file at `--config <path>`, which also reads the `FALCON_CONFIG`
   env var (`falcon-server/src/cli.rs:17`). A missing file is a friendly
   `ConfigError::Read`, not a figment diagnostic
   (`falcon-core/src/config.rs:57-62`).
3. Environment variables prefixed `FALCON_` with `__` as the nesting
   separator (`falcon-core/src/config.rs:65`), e.g.
   `FALCON_SERVER__BIND=0.0.0.0:3001`. Two `FALCON_`-prefixed variables are
   **reserved, not config keys**, and the env provider ignores them:
   `FALCON_CONFIG` (the CLI config-file path) and `FALCON_MASTER_KEY` (the
   default encryption key vault variable).

Layers merge key by key, with one exception: a tagged enum
(`storage.primary` by `kind`, `storage.encryption.key_vault` by `source`).
A layer naming a different variant from a lower layer replaces the lower
layers' value wholesale, so `kind = "s3"` does not inherit the default
filesystem `root`. A layer naming the same variant, or no tag (e.g.
`FALCON_STORAGE__PRIMARY__ROOT` alone), still merges key by key. Errors
still name the layer (file or env) a bad value came from.

Before extraction, `load` refuses any section that moved into the
database (`ingest`, `detection`, `face`, `audio`, `cameras`) in the file or
a `FALCON_*` variable, with `ConfigError::MovedToDatabase` naming the
section and `falcon config import`. After extraction it runs
`validator::Validate` on the tree, validates the encryption section via
`EncryptionConfig::check()` and enforces the `[auth]` rules below.
`cargo run -- config-validate` exercises exactly this path
(`falcon-server/src/main.rs:63-71`).

Every struct in the tree is `#[serde(deny_unknown_fields, default)]`
(`falcon-core/src/config.rs:28` and all sections): a misspelled key is a
load error, and any omitted key falls back to its default. A camera in an
import file requires `id`, `name` and `url`; every other key falls back to
the same default an API-added camera gets.

### Runtime settings and cameras

`falcon config import FILE` (`falcon-server/src/config_import.rs`) reads a
file shaped like the single configuration file used to be
(`ConfigImport`), so an old `falcon.toml` imports as it is and its
bootstrap sections are ignored. Each of `[ingest]`, `[detection]`,
`[face]`, `[plates]`, `[search]`, `[descriptions]`, `[audio]` present replaces
that section of the stored settings; one absent is left alone. Each
`[cameras.<label>]` is created or updated by its `id` (the label only names it in errors). A camera's password is read
once, from the variable `password_env` names, and sealed under the master
key; a URL carrying credentials is refused. Everything is checked before
anything is written, and a running server applies the result within its
10 s poll. `falcon camera doctor` reads no such file: it takes a camera's
URLs and credentials as flags
([reference/camera-report-v2](reference/camera-report-v2.md)).

The settings document has a revision: `PUT /api/settings` names the
revision it read and is refused with a 409 when another write landed first.
A saved document rebuilds the runtime in-process; one that cannot start
(a model that does not load) is rolled back and answered with a 422.

**Every key is consumed by exactly one component or does not exist.** A key
the wiring never reads is a bug in either the config or the wiring.

### Duration format

Fields marked `humantime_serde_compat` (`falcon-core/src/config.rs:715-797`)
accept either a bare integer (**seconds**) or a string with exactly **one**
suffix from `ms`, `s`, `m`, `h`, `d`. Compound strings like `"1h30m"` are
rejected, and a value whose seconds equivalent overflows `u64` is a parse
error, not an arithmetic wrap. Serialization round-trips to `"<n>s"` when
the value is a whole number of seconds, otherwise `"<n>ms"`
(`falcon-core/src/config.rs:720-727`).
Duration-typed keys: `storage.fallback_budget`, `storage.orphan_grace`,
`storage.orphan_sweep_interval`, `storage.snapshots.interval`,
`cluster.lease_ttl`,
`ingest.connect_timeout`,
`ingest.read_timeout`, `detection.motion_calibration`,
`detection.motion_static_time`, `detection.event_debounce`,
`detection.write_retry_max_age`, `auth.jwks_cache_ttl`, `auth.clock_skew`,
`audio.event_debounce`, `audio.trigger_cooldown`, `face.memory_retention`.

### `[server]` (`falcon-core/src/config.rs:143-172`)

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `bind` | `"0.0.0.0:3000"` | length ≥ 3 | `host:port` for the HTTP/GraphQL/HLS server |
| `ops_bind` | `"0.0.0.0:9464"` | length ≥ 3; differs from `bind` unless the port is `0` | `host:port` of the ops listener: `/metrics`, served **only** here, and the probes (adr/0076). Unauthenticated: keep it off the public edge |
| `public_origin` | unset | valid URL | origin used to materialize absolute URLs (HLS `liveStream`); falls back to `http://{bind}` (`falcon-server/src/wiring.rs:222`) |
| `cors_allow_origins` | `[]` | valid URLs | CORS origins; empty = same-origin only |
| `enable_ui` | `true` | — | expose the ops UI at `/ui` ([server/ops-ui](server/ops-ui.md)); disabled ⇒ routes not mounted (404) |
| `trusted_proxies` | `[]` | valid CIDR strings | proxy addresses whose `X-Forwarded-For` is honored when resolving the client IP ([api/http](api/http.md)). IPv4 and IPv6; a bare address means `/32` or `/128`. An entry that fails to parse is a **startup** validation error, not a silently-dropped rule |

The empty `trusted_proxies` default is deliberate: honoring
`X-Forwarded-For` unconditionally lets any direct client forge its own
address, so an empty list means the header is **never** honored and the
peer address always wins. Trust is opt-in per deployment, listing exactly
the proxies that actually front the process
([operations/reverse-proxy](operations/reverse-proxy.md)).

### `[observability]` (`falcon-core/src/config.rs:174-210`)

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `log_filter` | `"info,falcon=debug"` | length ≥ 1 | `tracing-subscriber` EnvFilter string; the **only** log-filter source — `RUST_LOG` is not read ([core/observability](core/observability.md) D2) |
| `log_json` | `false` | — | line-delimited JSON logs vs compact fmt |
| `otlp_endpoint` | unset | valid URL | OTLP gRPC endpoint; unset = no trace export |
| `service_name` | `"falcon"` | length ≥ 1 | `service.name` resource attribute |
| `trace_sample_ratio` | `1.0` | `[0.0, 1.0]` | span sample fraction |

### `[storage]` (`falcon-core/src/config.rs:212-286`)

| Key | Default | Meaning |
|---|---|---|
| `primary` | `{ kind = "filesystem", root = "data/segments" }` | segments are durable iff this write (or a fallback within budget) succeeds |
| `fallbacks` | `[]` | synchronous fallbacks tried in order when `primary` fails |
| `replicas` | `[]` | off-site copies of all footage and of database snapshots, retried until each replica has them and never blocking recording ([storage/redundancy](storage/redundancy.md)) |
| `fallback_budget` | `10s` | wall-clock budget for the primary→fallback chain |
| `encryption` | disabled | at-rest encryption, below |
| `chunk_duration` | `60s` | media per stored chunk (adr/0008): segments are appended to a camera's open chunk and the chunk is uploaded whole once it holds this much — one backend write and fsync per chunk, streamed from the spool file. `2s`–`5m` |
| `spool_dir` | `data/spool` | local directory an open chunk accumulates in until it is sealed; reconciled at boot after a crash. Never fsynced. Unused with the `memory` backend |
| `disk_min_free_bytes` | `1073741824` (1 GiB) | the least free space eviction keeps on the primary backend's disk (`disk_evict_enabled`), however little the cameras write ([storage/interface](storage/interface.md)). Never a `/readyz` input (adr/0076). Ignored unless the primary is a filesystem |
| `fsync_on_write` | `true` | fsync filesystem chunk and init writes (file + parent dir) after close so completed writes survive power loss ([storage/backends](storage/backends.md) D7); `false` opts out for flash-wear-sensitive installs. Memory/S3 ignore it |
| `orphan_sweep_enabled` | `true` | orphan reconciliation: delete stored objects under `cameras/` that no DB row references (crash-mid-put garbage; [stream/retention](stream/retention.md)) |
| `orphan_grace` | `1h` | objects younger than this are never considered orphans — protects in-flight writes |
| `orphan_sweep_interval` | `6h` | interval between passes after the initial post-boot pass |
| `orphan_max_delete_per_sweep` | `100` | per-pass deletion cap |
| `disk_evict_enabled` | `true` | disk eviction: with less free space on the primary backend's disk than `evict_horizon` of recording, or than `disk_min_free_bytes`, delete the oldest footage, event footage last — overriding every camera's `recording` settings, but never a retention hold; loud via the `storage:disk` health component and the `footage_evicted` event ([stream/retention](stream/retention.md), adr/0066). `false` = the disk goes on filling |
| `evict_horizon` | `1h` | how long recording must be able to go on, at the rate the cameras write now, in the space eviction keeps free; never more than half of what footage can use. `0s` = only `disk_min_free_bytes` |
| `disk_evict_hysteresis_bytes` | `536870912` (512 MiB) | how far past the point it starts at eviction goes on; at most a tenth of `store_quota_bytes` for the quota |
| `store_quota_bytes` | `0` (none) | the most footage all cameras together may keep, for object storage, which reports no free space: eviction treats what is left of it as free space, whatever `disk_evict_enabled` says. Counts footage only, not still frames, database snapshots or replicas |

`[storage.snapshots]`: sealed snapshots of a SQLite database, taken only while
a replica is configured
([operations/backup-restore](operations/backup-restore.md)):

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | take them. The master key is read from `storage.encryption.key_vault` even with `storage.encryption.enabled = false` |
| `interval` | `1h` | time between snapshots, at least `1m`. Footage newer than the last one is not indexed after a restore |
| `keep` | `24` | snapshots kept, at least 1 |

Backend tables are internally tagged with `kind`
(`falcon-core/src/config.rs:177-197`); `kind()` returns the same strings
(`falcon-core/src/config.rs:199-207`):

| `kind` | Fields | Notes |
|---|---|---|
| `filesystem` | `root` (path) | |
| `s3` | `bucket`, `region`, `prefix` (default `""`), `endpoint?`, `access_key_id?`, `secret_key_env?` | secret read from the env var named by `secret_key_env`; never in TOML |
| `memory` | — | tests and `dev-noauth` only |

`[storage.encryption]` (`falcon-core/src/config.rs:210-216`): `enabled`
(default `false`) and `key_vault`, internally tagged with `source`
(`falcon-core/src/config.rs:249-256`):

| `source` | Fields | Default |
|---|---|---|
| `env` | `var` — env var holding the base64 32-byte master key | `var = "FALCON_MASTER_KEY"` (`falcon-core/src/config.rs:258-264`) |
| `file` | `path` — file of exactly 32 key bytes | |

`EncryptionConfig::check()` rejects `enabled = true` unless the key vault is
reachable: the reference itself (`key_vault.var` / `key_vault.path`) must be
non-empty **and** the material it points at — the value of the named env var,
or the contents of the key file — must be present and non-empty.
`FalconConfig::load` invokes it (it does not merely define it).

### `[database]` (`falcon-core/src/config.rs:266-287`)

| Key | Default | Validation |
|---|---|---|
| `url` | `"sqlite://data/falcon.sqlite?mode=rwc"` | length ≥ 1; scheme `sqlite:`, `postgres://` or `postgresql://`, else boot fails with `UnsupportedUrl` |
| `max_connections` | `16` | `[1, 256]` |
| `auto_migrate` | `true` | — |
| `wal_autocheckpoint_pages` | `1000` | `≤ 1000000`; `0` disables auto-checkpointing |
| `journal_size_limit_bytes` | `67108864` | `≤ 68719476736` (64 GiB) |
| `checkpoint_on_shutdown` | `true` | — |

The URL's scheme picks the backend (adr/0006): SQLite for a single node,
PostgreSQL (`postgres://user:password@host/db`, TLS through `sslmode`) for
HA. The last three keys are SQLite's WAL checkpoint policy and do nothing on
PostgreSQL. They are the WAL checkpoint policy
([db/repositories](db/repositories.md) D9). Defaults reproduce SQLite's own
behaviour except for `journal_size_limit_bytes`, which caps a `-wal` file
that would otherwise stay at its high-water mark forever, and the
shutdown-time `TRUNCATE`. Lower `wal_autocheckpoint_pages` to shorten WAL
replay after an unclean stop; raise it to reduce checkpoint frequency on
flash-wear-sensitive hosts ([operations/host-setup](operations/host-setup.md)).

### `[cluster]` (`falcon-core/src/config/cluster.rs`)

How servers sharing one PostgreSQL database divide the cameras (adr/0075,
[operations/deployment](operations/deployment.md)).

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `replicas` | `1` | ≥ 1; exactly 1 with a `sqlite:` URL | how many servers the deployment runs. Only checked |
| `lease_ttl` | `15s` | `3s`–`5m` | the longest a camera stays without an owner after its server dies. Renewed three times within it, so a short one stops recording sooner when the database is slow. The same on every server |
| `advertise_host` | unset | an address or host name, no port | where the other servers reach this one, at the port of `server.bind`. Unset, live view, snapshots and the newest footage of its cameras answer only here |

SQLite serves one server: `serve` locks `<database>.lock` and refuses to
start while another holds it.

### `[ingest]` (`falcon-core/src/config.rs`)

Global RTSP ingest tuning ([stream/ingest](stream/ingest.md)). These bound
how long a camera session can sit in an undetectable-failure state.

| Key | Default | Meaning |
|---|---|---|
| `connect_timeout` | `10s` | budget for *each* RTSP setup phase (DESCRIBE, SETUP, PLAY); on expiry the attempt fails with `StreamError::Timeout` and the supervisor retries with backoff |
| `read_timeout` | `30s` | maximum silence between demuxed frames before the session is declared dead and torn down for reconnect |
| `max_consecutive_invalid_frames` | `30` | consecutive malformed access units tolerated (skipped + counted) before the session is torn down ([stream/ingest](stream/ingest.md) invalid-frame gate) |

**Rule:** both timeouts must be non-zero and
`max_consecutive_invalid_frames >= 1` — zero is a footgun (instant
timeout / zero tolerance), not a disable switch; validation rejects it at
load with an error naming the keys.

### `[detection]` (`falcon-core/src/config.rs:289-321`)

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `enabled` | `true` | — | master switch for object detection |
| `analysis_fps` | `5.0` | `[0.5, 30.0]` | frames a second each camera's analysis stream is sampled at; every access unit is still decoded ([ADR 0011](/developer/decisions/0011-cpu-only-analysis/)) |
| `analysis_lag_threshold` | `1s` | `[100ms, 10s]` | lag, from a frame's arrival to its detections, past which a camera's results are late; while they stay late its sampling rate is halved step by step, and restored once they come within half of this ([cv/pipeline](cv/pipeline.md#rate-shedding)) |
| `analysis_fps_floor` | `1.0` | `[0.5, 30.0]` | rate late results never lower sampling below; at or above `analysis_fps` it is never lowered |
| `model_path` | `"models/yolo11n.onnx"` | — | YOLO11n/YOLOv8n ONNX; the default is the pinned, bundled `yolo11n` ([ADR 0055](/developer/decisions/0055-pinned-model-manifest-and-falcon-models-fetch/)) |
| `input_size` | `320` | `[160, 1280]`, multiple of 32 | square model input side |
| `execution_provider` | `"auto"` | `auto`, `openvino`, `cpu` | `auto` uses OpenVINO when the runtime has it, else the CPU provider; `openvino` fails startup without it |
| `openvino_device` | `"AUTO"` | non-empty | OpenVINO `device_type`: `CPU`, `GPU` (Intel iGPU) or `AUTO` |
| `inference_threads` | `0` | `≤ 256` | cores the inference pool uses; `0` = every core but one |
| `max_batch` | `4` | `[1, 32]` | most regions, across cameras, in one inference batch |
| `max_regions_per_frame` | `3` | `[1, 16]` | most regions, around tracked objects and motion, one analysed frame submits; more are merged ([ADR 0059](/developer/decisions/0059-detector-regions-from-tracks-and-motion-gated-on/)) |
| `motion_frame_height` | `100` | `[50, 720]` | rows a frame is averaged down to before motion is looked for, as near as an integer factor comes; more finds smaller objects and lets more noise through ([cv/pipeline](cv/pipeline.md#motion-regions)) |
| `motion_contrast_normalization` | `true` | — | ask for a larger luma change in a contrasty scene, up to twice the camera's `motion_luma_threshold`, and ignore change beyond the scene's light and dark extremes; `false` applies the threshold as it is |
| `motion_calibration` | `1s` | `≤ 60s` | how long the motion background is learnt, with no motion reported, when analysis starts and after a lighting change |
| `motion_lightswitch_fraction` | `0.6` | `[0.1, 1.0]` | share of the unmasked frame that must change at once to be lighting: nothing is reported and calibration starts again. Not applied when masks leave less than a fifth of the frame |
| `motion_static_time` | `10s` | `[1s, 1h]` | change that stays put this long becomes background and stops triggering inference |
| `motion_min_frames` | `2` | `[1, 30]` | consecutive analysed frames with motion before inference; set `1` where cameras are analysed from main-stream keyframes, which are seconds apart |
| `model_sha256` | unset | — | lowercase-hex SHA-256, verified at startup |
| `confidence_threshold` | `0.45` | `[0.0, 1.0]` | median confidence, over its latest frames, a tracked object needs to be reported; above `0.6`, one that is never seen whole is not ([ADR 0059](/developer/decisions/0059-detector-regions-from-tracks-and-motion-gated-on/)) |
| `event_debounce` | `10s` | — | per (camera, label) debounce on new tracked objects |
| `review_gap` | `30s` | `≥ 1s` | how long a camera's review item stays open with none of its objects seen (adr/0038) |
| `decode_failure_threshold` | `10` | — | consecutive keyframe-decode failures per camera before `cv:camera:{id}` degrades ([cv/pipeline](cv/pipeline.md)); `0` disables the signal (failures still counted) |
| `write_retry_capacity` | `512` | — | deferred-write queue capacity for detection/face rows whose insert failed; overflow drops oldest loudly ([cv/pipeline](cv/pipeline.md)) |
| `write_retry_max_age` | `5m` | — | deferred rows older than this drop (loudly) instead of retrying forever |

### `[face]` (`falcon-core/src/config.rs:323-353`)

| Key | Default | Validation |
|---|---|---|
| `enabled` | `true` | — |
| `detector_model_path` | `"models/scrfd-500m.onnx"` | — |
| `detector_model_sha256` | unset | — |
| `embedder_model_path` | `"models/arcface-mbf.onnx"` | — |
| `embedder_model_sha256` | unset | — |
| `match_threshold` | `0.55` | `[0.0, 1.0]` |
| `match_margin` | `0.1` | `[0.0, 1.0]` |
| `unknown_threshold` | `0.3` | `[0.0, 1.0]` |
| `match_frames` | `3` | `[1, 20]` |
| `min_face_size` | `40` | `[0, 1000]`, pixels |
| `min_sharpness` | `30.0` | `>= 0.0` |
| `recognition_confidence` | `0.65` | `[0.0, 1.0]` |
| `memory_enabled` | `false` | needs the master key |
| `memory_retention` | `7d` | `[1h, 90d]` |
| `memory_max_faces` | `500` | `[1, 1000]` |
| `detector_confidence` | `0.5` | `[0.0, 1.0]` |

`match_margin` to `recognition_confidence` decide when a face is named, and
the `memory_*` keys whether faces nobody recognised are kept to enroll from:
see [cv/face](cv/face.md).

### `[plates]`

[Licence plates](cv/pipeline.md#licence-plates) of tracked vehicles
(adr/0080). **Off by default**: nothing is loaded or stored until `enabled`
is set, object detection runs, and both models are installed (`falcon models
fetch --model plate-detector --model plate-reader`).

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `enabled` | `false` | — | read plates on every analysed camera |
| `detector_model_path` | `"models/plate-detector.onnx"` | — | finds the plate on a vehicle |
| `detector_model_sha256` | unset | — | |
| `reader_model_path` | `"models/plate-reader.onnx"` | — | reads it |
| `reader_model_sha256` | unset | — | |
| `min_confidence` | `0.9` | `[0.0, 1.0]` | confidence every character needs for a read to count |
| `match_frames` | `3` | `[1, 20]` | reads that must agree before a plate is stored |

### `[search]`

[Events searched in words](cv/search.md) (adr/0081). **Off by default**:
nothing is loaded or stored until `enabled` is set and all three files are
installed (`falcon models fetch --model clip-image --model clip-text --model
clip-vocabulary`).

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | embed event thumbnails and answer `GET /api/search` |
| `image_model_path` | `"models/clip-image.onnx"` | embeds thumbnails; another one embeds all of them anew |
| `image_model_sha256` | unset | |
| `text_model_path` | `"models/clip-text.onnx"` | embeds what is searched for; of the same CLIP |
| `text_model_sha256` | unset | |
| `vocabulary_path` | `"models/clip-vocabulary.txt"` | the text model's byte-pair vocabulary |
| `vocabulary_sha256` | unset | |

### `[descriptions]`

[Events described in a sentence](cv/descriptions.md) (adr/0083).
**Experimental and off by default**: nothing is loaded or stored until
`enabled` is set and all four files are installed (`falcon models fetch --model
smolvlm-vision --model smolvlm-embeddings --model smolvlm-decoder --model
smolvlm-vocabulary`).

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | write a `description` for each review item |
| `vision_model_path` | `"models/smolvlm-vision.onnx"` | sees the picture |
| `vision_model_sha256` | unset | |
| `embeddings_model_path` | `"models/smolvlm-embeddings.onnx"` | turns tokens into the decoder's input |
| `embeddings_model_sha256` | unset | |
| `decoder_model_path` | `"models/smolvlm-decoder.onnx"` | writes the sentence |
| `decoder_model_sha256` | unset | |
| `vocabulary_path` | `"models/smolvlm-vocabulary.json"` | the three models' vocabulary |
| `vocabulary_sha256` | unset | |

### `[audio]`

Sound-event classification ([cv/audio](cv/audio.md)). The whole subsystem is
**off by default** — with `enabled = false` nothing is demuxed, no model is
loaded, and every other key in the section is inert.

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `enabled` | `false` | — | master switch for audio demux and classification |
| `model_path` | `"models/yamnet.onnx"` | — | YAMNet ONNX path |
| `model_sha256` | unset | — | lowercase-hex SHA-256, verified at startup |
| `confidence_threshold` | `0.60` | `[0.0, 1.0]` | minimum mapped-class score to emit a sound event |
| `max_batch` | `9` | `[1, 64]` | most 0.96 s windows, across cameras, in one YAMNet run; `9` is one camera's 4.8 s buffer |
| `event_debounce` | `30s` | — | per (camera, class) debounce |
| `trigger_recording` | `true` | — | let a sound event open the motion gate; inert while `enabled = false` |
| `trigger_classes` | `["sharp_sound", "alarm", "glass_break"]` | each entry ∈ {`sharp_sound`, `alarm`, `glass_break`, `speech`}; anything else is a load error naming the entry | classes that may trigger recording |
| `trigger_cooldown` | `30s` | — | how long a triggering event holds the motion gate open |

### `[auth]` (`falcon-core/src/config.rs:355-388`)

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | `false` makes every presented credential the synthetic admin; refused unless the `dev-noauth` feature is compiled in |
| `session_ttl` | `720h` (30 days) | how long a login session lives from sign-in; use does not extend it |
| `login_max_failures` | `5` | failed sign-ins within `login_window` that lock a username, or a client address, out; `>= 1` |
| `login_window` | `15m` | the window failed sign-ins are counted over, and the longest a lockout lasts |
| `issuer` | unset | OIDC issuer URL (`iss` claim + discovery); unset, only local accounts sign in |
| `audience` | unset | expected `aud` claim |
| `roles_claim` | `"roles"` | token claim whose values (`viewer`, `operator`, `admin`; highest wins) set an OIDC account's role; naming none keeps its role |
| `jwks_cache_ttl` | `600s` | JWKS document cache TTL |
| `clock_skew` | `30s` | leeway for `iat`/`exp` validation |
| `browser_client_id` | `"falcon-web"` | the public OIDC client id the first-party web frontend uses for its browser PKCE login flow ([api/auth](api/auth.md)); served to the frontend as static config, not a secret |

**Rules.** OIDC is optional (adr/0005): `issuer` and `audience` are set
together or not at all, and load fails naming both when only one is.
`session_ttl` and `login_window` are non-zero. The example config ships
local accounts only; the development stack turns OIDC on via
`FALCON_AUTH__ISSUER`/`FALCON_AUTH__AUDIENCE` to point at its bundled dex
(`deploy/falcon.example.toml`, `deploy/dev/compose.yaml`). A drift-guard test
runs the example through `falcon config-validate`
(`falcon-server/tests/example_config.rs`).

### `[cameras.<label>]` (`falcon-core/src/config.rs:629-662`)

`cameras` is a `BTreeMap<String, CameraConfig>`: the key is a stable human
label, the embedded `id` is the UUID used in the database
(`falcon-core/src/config.rs:44-46`).

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `id` | required | UUID | the `CameraId` |
| `name` | required | length ≥ 1 | display name |
| `url` | required | scheme ∈ {rtsp, synthetic} | frame source: `rtsp://` = production RTSP ingest; `synthetic://` = built-in test-pattern ingest (dev/test/bench) |
| `substream_url` | unset | scheme ∈ {rtsp, synthetic} | the low-resolution H.264 substream (about 640x360) motion and object detection analyse instead of `url`; same credentials. Unset, analysis sees only the main stream's keyframes |
| `username` | unset | requires `password_env` | camera credentials, sealed with the password in the database (API: `credentials`; responses show only `has_credentials`) |
| `password_env` | unset | import only | variable the importer reads the password from; never stored |
| `onvif_url` | unset | scheme ∈ {http, https} | ONVIF device-service endpoint (conventionally `http://<host>/onvif/device_service`), consumed by the pull-point event subscription (`onvif_events`, [stream/onvif](stream/onvif.md) D7). **ONVIF is opt-in per camera**: unset means Falcon never speaks ONVIF to the camera. ONVIF authenticates with the same `username`/`password_env` pair as RTSP |
| `onvif_events` | `false` | requires `onvif_url` | subscribe to the camera's ONVIF pull-point event stream and feed its motion into recording ([stream/recording](stream/recording.md) "ONVIF-triggered force-open", [stream/onvif](stream/onvif.md) D6). When the camera uses `motion` mode the device's motion reinforces Falcon's visual gate and takes over if that analysis proves impossible for the camera's codec; otherwise it becomes the gate. Opt-in per camera for the same reason `onvif_url` is: capability is declared, never guessed |
| `motion_source` | `luma` | `luma` \| `onvif` \| `both`; `onvif` and `both` require `onvif_events` | what triggers analysis (adr/0035). `luma`: Falcon's motion regions on every sampled frame. `onvif`: the analysis stream is decoded only while the camera reports motion, and inference covers the whole frame in tiles. `both`: either triggers. Until the camera has sent a motion notification, or while its event feed is lost, `onvif` and `both` analyse as `luma` |
| `onvif_motion_hold_seconds` | `5.0` | f64, `[0.0, 3600.0]` | how long analysis continues after the camera reports motion ended (`onvif`, `both`) |
| `onvif_max_alarm_seconds` | `300.0` | f64, `[0.0, 86400.0]`; `0` = never | a camera alarm with no motion-off for this long stops triggering analysis until a fresh motion-start (`onvif`, `both`); recording is unaffected |
| `transport` | `tcp` | `tcp` \| `udp` | preferred RTP transport (`falcon-core/src/config.rs:437-443`) |
| `segment_duration_seconds` | `2.0` | `[1.0, 60.0]` | target segment length; rounded to keyframe boundaries |
| `llhls` | `true` | bool | serve live view as Low-Latency HLS, about 1.5 s behind the camera (adr/0068, [stream/hls](stream/hls.md) "Low latency"). Off serves plain HLS, several seconds behind. Recordings are the same either way |
| `part_duration_seconds` | `0.5` | `[0.1, 4.0]`, `≤ segment_duration_seconds` | target LL-HLS part length. Live view runs about three parts behind the camera, so shorter is closer and costs more requests, CPU and RAM. No effect with `llhls` off |
| `recording` | see below | table | recording mode, schedule and retention tiers (adr/0044) |
| `recording.mode` | `continuous` | `continuous` \| `motion` \| `events` | what retention keeps outside every schedule window: every chunk, chunks with motion (a motion gate runs), or only chunks overlapping a review item. Every frame is recorded whatever the mode |
| `recording.continuous_days` | `7` | `[0, 3650]`; `0` = forever | days to keep chunks the mode keeps that overlap no review item |
| `recording.event_days` | `30` | `[0, 3650]`; `0` = forever | days to keep chunks overlapping a review item (not marked false positive), when longer than `continuous_days` |
| `recording.quota_bytes` | `0` | u64; `0` = none | most bytes of tiered footage the camera keeps (a chunk awaiting its tier is not counted); over it, the oldest non-event chunks go first, then the oldest event chunks |
| `recording.pre_roll_seconds` | `10` | `[0, 300]` | footage before a review item or motion kept with it |
| `recording.post_roll_seconds` | `10` | `[0, 300]` | footage after a review item or motion kept with it |
| `recording.schedule.utc_offset` | `+00:00` | `±HH:MM` or `Z`, at most ±18:00 | the fixed offset schedule windows are read in; it does not follow daylight saving time |
| `recording.schedule.windows` | `[]` | array of tables; windows sharing a day may not overlap | weekly windows that switch the mode |
| `recording.schedule.windows[].days` | required | non-empty, each of `monday`…`sunday` once | the days the window covers |
| `recording.schedule.windows[].start` / `end` | required | `HH:MM`, `start < end`, `end` may be `24:00` | the window's span each day; split a window across midnight in two |
| `recording.schedule.windows[].mode` | required | as `recording.mode` | the mode inside the window |
| `motion_sensitivity` | `0.02` | f32, `(0.0, 1.0]` | fraction of a zone's pixels that must change before the zone fires ([stream/recording](stream/recording.md)) |
| `motion_luma_threshold` | `12` | u8, `[1, 255]` | per-pixel luma delta (of 0..255) counted as changed, by the motion gate and by the analysis motion regions; below it is sensor noise. The regions ask for up to twice as much in a contrasty scene (`detection.motion_contrast_normalization`) |
| `motion_cooldown_seconds` | `10.0` | f64, `[0.0, 3600.0]` | how long motion must stay absent before the gate returns to idle |
| `zones` | `[]` | array of tables | named polygon motion zones; empty = one implicit zone covering the whole frame at `motion_sensitivity` |
| `zones[].name` | required | String, non-empty, unique within the camera | zone label used in logs and events |
| `zones[].polygon` | required | array of `[f64; 2]`, ≥ 3 vertices, each coordinate in `[0.0, 1.0]` | normalized-coordinate polygon, resolution-independent |
| `zones[].sensitivity` | inherits `motion_sensitivity` | f32, `(0.0, 1.0]` | per-zone override of the firing fraction |
| `zones[].objects` | `[]` | array of non-empty labels | labels the zone counts toward alerts; empty counts every label (adr/0038) |
| `zones[].min_area` | `0.0` | f32, `[0.0, 1.0)` | smallest object box the zone counts, as a fraction of the frame |
| `zones[].loitering_seconds` | `0.0` | f64, `[0, 86400]` | media time an object must stay in the zone before it counts |
| `masks` | `[]` | array of tables | named polygons blanked in every analysis frame before motion and inference; recorded footage is not masked (adr/0038) |
| `masks[].name` | required | String, non-empty, unique within the camera | mask label |
| `masks[].polygon` | required | as `zones[].polygon` | the region analysis never sees |
| `detection_enabled` | required | — | run object detection on this camera |
| `face_enabled` | required | — | run face recognition on this camera |
| `talkback_enabled` | `false` | bool | take audio for the camera's speaker over its ONVIF backchannel ([api/http](api/http.md#talk-back-adr0082)). Tested only against a fake camera |

**Zone rasterization rule:** a polygon that rasterizes to an **empty mask**
at the 320x180 analysis resolution is a **load error**, not a silently dead
zone. A zone too small or too degenerate to ever contain a pixel would
otherwise look configured and detect nothing — the same failure class as a
camera "recording" a test card.

**Where a camera's keys live (adr/0046):** on its row. Zones and masks
are `cameras.zones_json` and `cameras.masks_json`, written with
`PUT`/`DELETE /api/cameras/{id}/zones` and `/masks`; recording settings
are `cameras.recording_json`, written with
`PUT`/`DELETE /api/cameras/{id}/recording` (adr/0044). An import writes
all three. A camera with no recording settings stored records
continuously and keeps footage forever.

**Review items (adr/0038):** a camera's confirmed objects are grouped
into one review item until none is seen for `detection.review_gap`. An
object counts in a zone when the bottom centre of its box is inside it and
it passes the zone's `objects`, `min_area` and `loitering_seconds`; an item
with such an object is an `alert`, otherwise a `detection`. A camera
without zones makes every item an alert. An item whose closing write was
lost (a crash, or a write that kept failing) is closed at boot, when its
camera's analysis restarts and once failing writes recover, ending at its last reported detection.

Cross-field rules live in `validate_camera_config`
(`falcon-core/src/config.rs`). Per-camera validation errors carry the
offending camera key in an owned error message under the static `cameras`
field — no `Box::leak` of a fabricated `&'static str`. `url`, `username`,
`password_env`, and `transport` are consumed by `RetinaCameraIngest` on the
`rtsp://` ingest path ([stream/ingest](stream/ingest.md)): the URL and
transport drive the retina session, and the password is read at `start` from
the env var named by `password_env`.

`onvif_url` is consumed by the camera chain's ONVIF motion source
(`build_onvif_motion_source`) when `onvif_events` is set; a non-HTTP(S)
value fails load with the pinned message
`camera.onvif_url scheme must be http or https`.

Rejected schemes fail load with the pinned message
`camera.url scheme must be rtsp or synthetic`. There is deliberately no
`http`/`https` acceptance: HTTP/MJPEG ingest is a pinned non-goal
([stream/ingest](stream/ingest.md) D7), and accepting the scheme used to
silently select the synthetic test-pattern ingest — a surveillance camera
that "records" a test card is worse than a startup error.

**`synthetic://` query parameters** (validated at load, in the
`deny_unknown_fields` spirit — unknown or out-of-range parameters are load
errors): `fps` ∈ [1, 240] overrides the frame interval to `1/fps`;
`keyframe_every` ∈ [1, 3600] overrides the keyframe cadence. Without
parameters the cadence is one keyframe per target segment duration
([server/wiring](server/wiring.md) pinned constants). Example:
`synthetic://cam/stream?fps=30&keyframe_every=30`.

## Decisions

- **D1 — Figment layering (defaults → TOML → env).** One extraction point,
  one precedence rule, and `Serialized::defaults` guarantees the defaults
  and the serde model can never diverge. A tagged enum switched to
  another variant by a higher layer replaces the lower layers' value
  instead of merging into it (issue #101); the defaults stay a layer,
  pruned per key, so tag-less field overrides keep working. Rejected: hand-rolled
  `env::var` overrides (scattered precedence) and clap-only config (no
  file story for 20+ keys).
- **D2 — `deny_unknown_fields` everywhere.** A typo'd key must be a startup
  error, not a silently ignored line; surveillance retention settings are
  too important to fail open. The cost — additive config changes require a
  binary that knows the key — is acceptable for a single-binary product.
- **D3 — Minimal humantime subset instead of the `humantime_serde` crate.**
  Bare-seconds integers plus one suffix (`ms`/`s`/`m`/`h`/`d`) covers every
  real key without another dependency (`falcon-core/src/config.rs:446-448`).
  Compound durations are rejected on purpose: one format, one parse.
- **D4 — `BTreeMap` for an import's `cameras`.** Deterministic order
  makes imports, logs and tests reproducible.
- **D5 — Secrets are never in clear at rest.** TOML never holds a secret:
  S3 secrets via `secret_key_env`, the master key via the `env` key vault.
  Camera passwords are sealed under the master key in the database
  (`credentials_sealed`, adr/0046); an import reads each from the variable
  its `password_env` names. Config files can be committed and shipped in
  images.

## Assumptions

- **A1** — The bootstrap *file* is immutable for the process lifetime;
  changing a key means restarting the process. Everything else lives in
  the database and applies without a restart: camera writes through the
  reconciler, settings writes by rebuilding the runtime generation
  ([server/wiring](server/wiring.md), adr/0046).
- **A2** — The process environment is trusted: anyone able to set
  `FALCON_*` env vars is an operator.
- **A3** — Defaults are development-oriented (`bind` on 3000, relative
  `data/` paths, ops UI on); production deployments always supply a
  TOML file (`deploy/falcon.example.toml` is the template;
  `deploy/cameras.example.toml` is the import template).

## Current deviations

None. *(V5 — the "every key consumed or deleted" umbrella — emptied and
deleted per its own rule: its final item, the `[audio]` section, was struck
by S68 (`AudioConfig` exists, `build_audio_rig`/`select_audio_classifier`
consume the model and threshold keys, the analyzer consumes the debounce
and trigger keys, and the composition root wires `audio.enabled` to
`RetinaCameraIngest::with_audio` — [cv/audio](cv/audio.md),
[server/wiring](server/wiring.md)). Earlier strikes: `decode.backend` by
S62 (the `[decode]` section was later removed with NVDEC, adr/0013), the zone keys by S65, the scalar motion keys by S64,
`server.trusted_proxies` by S58, `auth.browser_client_id` by S71. Number
retired, never reused.)*
