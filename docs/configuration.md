# Configuration

**Owns:** `falcon-core/src/config.rs`, `deploy/falcon.example.toml`
**Related:** [architecture](architecture.md), [core/errors](core/errors.md), [storage/encryption](storage/encryption.md), [api/auth](api/auth.md), [server/wiring](server/wiring.md), [server/runtime](server/runtime.md)

## Purpose

One typed configuration tree (`FalconConfig`) is the sole input to the
composition root: every tunable in the system is a key in this tree, loaded
once at startup, validated before any service starts, and then passed down
by value. This document is the complete key reference — sections, defaults,
validation rules, and the duration string format.

## Design

### Loading and precedence

`FalconConfig::load(path)` (`falcon-core/src/config.rs:52`) layers three
figment sources, later wins:

1. Built-in defaults (`Serialized::defaults(FalconConfig::default())`,
   `falcon-core/src/config.rs:53`).
2. The TOML file at `--config <path>`, which also reads the `FALCON_CONFIG`
   env var (`falcon-server/src/cli.rs:17`). A missing file is a friendly
   `ConfigError::Read`, not a figment diagnostic
   (`falcon-core/src/config.rs:57-62`).
3. Environment variables prefixed `FALCON_` with `__` as the nesting
   separator (`falcon-core/src/config.rs:65`), e.g.
   `FALCON_SERVER__BIND=0.0.0.0:3001`.

After extraction, `load` runs `validator::Validate` on the tree, then
explicitly validates each `cameras.*` entry (because `#[validate(nested)]`
does not descend into map values), surfacing the first failure with the
offending camera key (`falcon-core/src/config.rs:67-81`). `load` also
validates the encryption section via `EncryptionConfig::check()` — see V2.
`cargo run -- config validate` exercises exactly this path
(`falcon-server/src/main.rs:51`).

Every struct in the tree is `#[serde(deny_unknown_fields, default)]`
(`falcon-core/src/config.rs:28` and all sections): a misspelled key is a
load error, and any omitted key falls back to its default.

**Every key is consumed by exactly one component or does not exist.** A key
the wiring never reads is a bug in either the config or the wiring (see V1).
Keys whose consumer is a designed-but-unshipped component (the RTSP ingest
path) are not dead — they are pending [architecture](architecture.md) V2.

### Duration format

Fields marked `humantime_serde_compat` (`falcon-core/src/config.rs:448-518`)
accept either a bare integer (**seconds**) or a string with exactly **one**
suffix from `ms`, `s`, `m`, `h`, `d`. Compound strings like `"1h30m"` are
rejected. Serialization round-trips to `"<n>s"` when the value is a whole
number of seconds, otherwise `"<n>ms"` (`falcon-core/src/config.rs:453-460`).
Duration-typed keys: `storage.fallback_budget`, `detection.interval`,
`detection.event_debounce`, `auth.jwks_cache_ttl`, `auth.clock_skew`.

### `[server]` (`falcon-core/src/config.rs:88-111`)

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `bind` | `"0.0.0.0:3000"` | length ≥ 3 | `host:port` for the HTTP/GraphQL/HLS server |
| `public_origin` | unset | valid URL | origin used to materialize absolute URLs (HLS `liveStream`); falls back to `http://{bind}` (`falcon-server/src/wiring.rs:222`) |
| `cors_allow_origins` | `[]` | valid URLs | CORS origins; empty = same-origin only |
| `enable_playground` | `true` | — | expose GraphQL Playground at `/playground` |

### `[observability]` (`falcon-core/src/config.rs:115-141`)

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `log_filter` | `"info,falcon=debug"` | length ≥ 1 | `tracing-subscriber` EnvFilter string; the **only** log-filter source — `RUST_LOG` is not read ([core/observability](core/observability.md) D2) |
| `log_json` | `false` | — | line-delimited JSON logs vs compact fmt |
| `otlp_endpoint` | unset | valid URL | OTLP gRPC endpoint; unset = no trace export |
| `service_name` | `"falcon"` | length ≥ 1 | `service.name` resource attribute |
| `trace_sample_ratio` | `1.0` | `[0.0, 1.0]` | span sample fraction |

### `[storage]` (`falcon-core/src/config.rs:145-175`)

| Key | Default | Meaning |
|---|---|---|
| `primary` | `{ kind = "filesystem", root = "data/segments" }` | segments are durable iff this write (or a fallback within budget) succeeds |
| `fallbacks` | `[]` | synchronous fallbacks tried in order when `primary` fails |
| `replicas` | `[]` | async replicas; failures logged, never block recording |
| `fallback_budget` | `10s` | wall-clock budget for the primary→fallback chain |
| `encryption` | disabled | at-rest encryption, below |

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

`EncryptionConfig::check()` (`falcon-core/src/config.rs:222-246`) rejects
`enabled = true` with an empty `key_vault.var` / `key_vault.path`.

### `[database]` (`falcon-core/src/config.rs:266-287`)

| Key | Default | Validation |
|---|---|---|
| `url` | `"sqlite://data/falcon.sqlite?mode=rwc"` | length ≥ 1 |
| `max_connections` | `16` | `[1, 256]` |
| `auto_migrate` | `true` | — |

### `[detection]` (`falcon-core/src/config.rs:289-321`)

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `enabled` | `true` | — | master switch for object detection |
| `interval` | `500ms` | — | per-camera max detection rate |
| `model_path` | `"models/yolov8n.onnx"` | — | YOLO ONNX path |
| `model_sha256` | unset | — | lowercase-hex SHA-256, verified at startup |
| `confidence_threshold` | `0.45` | `[0.0, 1.0]` | minimum confidence to publish |
| `event_debounce` | `10s` | — | per (camera, label) debounce |

### `[face]` (`falcon-core/src/config.rs:323-353`)

| Key | Default | Validation |
|---|---|---|
| `enabled` | `true` | — |
| `detector_model_path` | `"models/retinaface.onnx"` | — |
| `detector_model_sha256` | unset | — |
| `embedder_model_path` | `"models/arcface.onnx"` | — |
| `embedder_model_sha256` | unset | — |
| `match_threshold` | `0.55` | `[0.0, 1.0]` |
| `detector_confidence` | `0.7` | `[0.0, 1.0]` |

### `[auth]` (`falcon-core/src/config.rs:355-388`)

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | `false` skips JWT verification; refused unless the `dev-noauth` feature is compiled in (`falcon-server/src/wiring.rs:245-251`) |
| `issuer` | unset | OIDC issuer URL (`iss` claim + discovery) |
| `audience` | unset | expected `aud` claim |
| `client_id` | unset | OIDC client ID (reserved for the admin UI) |
| `jwks_cache_ttl` | `600s` | JWKS document cache TTL |
| `clock_skew` | `30s` | leeway for `iat`/`exp` validation |

**Rule: `enabled = true` requires `issuer` and `audience`.** Validation
enforces this at load time with an error naming the missing keys — a
from-defaults start must fail with a message that says exactly what to set
(see V4). The example config ships `enabled = false`
(`deploy/falcon.example.toml:48`).

### `[cameras.<label>]` (`falcon-core/src/config.rs:390-435`)

`cameras` is a `BTreeMap<String, CameraConfig>`: the key is a stable human
label, the embedded `id` is the UUID used in the database
(`falcon-core/src/config.rs:44-46`).

| Key | Default | Validation | Meaning |
|---|---|---|---|
| `id` | required | UUID | the `CameraId` |
| `name` | required | length ≥ 1 | display name |
| `url` | required | scheme ∈ {rtsp, http, https} | frame source; HTTP is best-effort MJPEG |
| `username` | unset | requires `password_env` | camera credentials |
| `password_env` | unset | — | env var holding the password |
| `transport` | `tcp` | `tcp` \| `udp` | preferred RTP transport (`falcon-core/src/config.rs:437-443`) |
| `segment_duration_seconds` | required | `[1.0, 60.0]` | target segment length; rounded to keyframe boundaries |
| `retention_days` | required | `[0, 3650]` | `0` = keep forever |
| `motion_gating` | required | — | gate recording on motion; off = always record |
| `detection_enabled` | required | — | run object detection on this camera |
| `face_enabled` | required | — | run face recognition on this camera |

Cross-field rules live in `validate_camera_config`
(`falcon-core/src/config.rs:422-435`). Per-camera validation errors use
owned field names — no `Box::leak` (see V3). `url`, `username`,
`password_env`, and `transport` are consumed by the RTSP ingest path, which
is not yet shipped ([architecture](architecture.md) V2); they are pending,
not dead.

## Decisions

- **D1 — Figment layering (defaults → TOML → env).** One extraction point,
  one precedence rule, and `Serialized::defaults` guarantees the defaults
  and the serde model can never diverge. Rejected: hand-rolled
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
- **D4 — `BTreeMap` for `cameras`.** Deterministic iteration order makes
  wiring, logs, and tests reproducible. This matters today because the
  retention sweeper takes "the first camera's" `retention_days`
  (`falcon-server/src/wiring.rs:170-175`) — with a `HashMap` that would be
  nondeterministic across restarts.
- **D5 — Secrets are env-indirect.** TOML never holds a secret: S3 secrets
  via `secret_key_env`, camera passwords via `password_env`, master key via
  the `env` key vault. Config files can be committed and shipped in images.

## Assumptions

- **A1** — Configuration is immutable for the process lifetime; there is no
  reload. Changing a key means restarting the process
  ([architecture](architecture.md) D5 makes restarts cheap).
- **A2** — The process environment is trusted: anyone able to set
  `FALCON_*` env vars is an operator.
- **A3** — Defaults are development-oriented (`bind` on 3000, relative
  `data/` paths, playground on); production deployments always supply a
  TOML file (`deploy/falcon.example.toml` is the template).

## Current deviations

- **V1** — Dead keys: several keys are parsed and validated but consumed by
  nothing. `server.cors_allow_origins`
  (`falcon-core/src/config.rs:97`; no CORS layer exists anywhere in
  `falcon-server`/`falcon-api`), `detection.enabled` and
  `detection.interval` and `detection.model_path`/`model_sha256` (the
  wiring unconditionally builds a stub detector and never reads them,
  `falcon-server/src/wiring.rs:65`, `falcon-server/src/wiring.rs:189-195`),
  `face.detector_confidence` and the face model path/sha keys (stub face
  pipeline, `falcon-server/src/wiring.rs:66-75`), `auth.client_id`
  (`falcon-api/src/auth.rs` reads only issuer/audience/TTL/skew),
  `cameras.*.motion_gating` (wiring always installs `AlwaysRecord`,
  `falcon-server/src/wiring.rs:126`), and `cameras.*.detection_enabled` /
  `cameras.*.face_enabled` (wiring only reads the global `face.enabled`,
  `falcon-server/src/wiring.rs:66`, `falcon-server/src/wiring.rs:193`).
  Target: each key is wired to its consumer or deleted.
- **V2** — `EncryptionConfig::check()` exists
  (`falcon-core/src/config.rs:222`) but `FalconConfig::load` never calls it
  (`falcon-core/src/config.rs:52-83`): `enabled = true` with an empty vault
  reference passes validation and fails later at runtime. Target: `load()`
  invokes it.
- **V3** — The per-camera validation error path leaks memory:
  `Box::leak(format!("cameras.{key}")…)` fabricates the `&'static str`
  field name that `validator::ValidationErrors::add` requires
  (`falcon-core/src/config.rs:74`). Harmless in practice (validation
  failures abort startup) but still a leak on the happy-to-retry `config
  validate` path. Target: build the error with owned field names.
- **V4** — The auth footgun is not caught at load: `auth.enabled` defaults
  `true` with `issuer`/`audience` `None`
  (`falcon-core/src/config.rs:377-388`), so a from-defaults start passes
  config validation and dies later in `OidcVerifier::from_config` with the
  bare messages `auth.issuer not configured` / `auth.audience not
  configured` (`falcon-api/src/auth.rs:128`, `falcon-api/src/auth.rs:135`).
  Target: `load()` enforces the rule "`auth.enabled = true` requires
  `issuer` + `audience`" and the error message names both keys and the
  `auth.enabled = false` + `dev-noauth` escape hatch.
