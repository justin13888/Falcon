---
title: "Database schema"
status: draft
---

**Owns:** `falcon-db/migrations/sqlite/*.sql`, `falcon-db/migrations/postgres/*.sql`, `falcon-db/src/types.rs`
**Related:** [repositories.md](repositories.md) (how rows are read/written), [../storage/interface.md](../storage/interface.md) (the `storage_key` namespace), [../stream/hls.md](../stream/hls.md) (consumer of `init_storage_key`), [../core/event-bus.md](../core/event-bus.md) (the `CameraState` enum), [../cv/audio.md](../cv/audio.md) (writer of `audio_events`).

## Purpose

The database (SQLite on a single node, PostgreSQL for HA; adr/0006) is
Falcon's metadata plane: cameras and their lifecycle, recording
sessions, segment rows (the index into object storage), CV events, face
identities, and the audit trail. This document pins the schema — six
migrations, all shipped (0005 audio events landed after 0006 camera zones;
the numbers stay in pinned order) — and the Rust row types and codecs in
`types.rs` that mirror it.

## Design

### Conventions

| Convention | Detail |
|---|---|
| IDs | UUIDv7, stored as canonical hyphenated `TEXT` (`0001_init.sql:2-3`); typed wrappers from `falcon-core` on the Rust side (`types.rs:1-8`). |
| Timestamps | RFC 3339 `TEXT`, always UTC with nine fractional digits (`SqlTimestamp`, `falcon-db/src/time.rs`). Lexicographic order on the column equals chronological order, which every `ORDER BY … DESC` index relies on. |
| Booleans | `INTEGER` 0/1 (e.g. `is_keyframe_aligned`, `0001_init.sql:38`; read back as `!= 0`). |
| Bounding boxes | Four `REAL` columns `bbox_xmin/ymin/xmax/ymax`, surfaced in Rust as `bbox: [f32; 4]` (`types.rs:115`, `types.rs:146`). |
| Enum columns | Plain `TEXT`; legal values are enforced by the Rust `parse` functions, not `CHECK` constraints (`types.rs:44-53`, `types.rs:82-89`, `types.rs:177-184`). |
| JSON payloads | `details_json TEXT`, serialized/deserialized as `serde_json::Value` by the repositories. |

### PostgreSQL

`falcon-db/migrations/postgres/` holds one twin per SQLite migration, with
the same number and the same resulting tables, columns and indexes
(adr/0037). Every value keeps its SQLite storage form so one repository
implementation serves both:

| SQLite | PostgreSQL |
|---|---|
| `TEXT` id | `TEXT` |
| `TEXT` timestamp | `TEXT COLLATE "C"`, byte order as in SQLite whatever the database collation |
| `TEXT` name a list sorts by (`cameras.name`, `face_identities.name`) | `TEXT COLLATE "C"` |
| `INTEGER` | `BIGINT` |
| `INTEGER` 0/1 boolean | `BOOLEAN` |
| `REAL` holding an `f64` (`duration_seconds`) | `DOUBLE PRECISION` |
| `REAL` holding an `f32` (confidence, bbox, similarity) | `REAL` |
| `BLOB` | `BYTEA` |
| `INTEGER PRIMARY KEY AUTOINCREMENT` (`event_journal.seq`) | `BIGINT GENERATED ALWAYS AS IDENTITY`; may skip values, never repeats |
| `sqlite_sequence` row for `event_journal` | `event_journal_high_water.pruned_seq` |

A new migration adds both files under the same number.

### Migration 0001 — cameras, recordings, segments, events

`0001_init.sql`, reproduced:

```sql
CREATE TABLE cameras (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    url          TEXT NOT NULL,
    transport    TEXT NOT NULL DEFAULT 'tcp',
    state        TEXT NOT NULL DEFAULT 'disabled', -- disabled|connecting|healthy|degraded|unhealthy
    state_detail TEXT,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);

CREATE TABLE recordings (
    id         TEXT PRIMARY KEY,
    camera_id  TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT,
    status     TEXT NOT NULL DEFAULT 'active', -- active|completed|failed
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);
CREATE INDEX idx_recordings_camera_started ON recordings(camera_id, started_at DESC);
CREATE INDEX idx_recordings_status ON recordings(status, started_at DESC);

CREATE TABLE segments (
    id               TEXT PRIMARY KEY,
    recording_id     TEXT NOT NULL,
    camera_id        TEXT NOT NULL,
    sequence         INTEGER NOT NULL,
    started_at       TEXT NOT NULL,
    duration_seconds REAL NOT NULL,
    size_bytes       INTEGER NOT NULL,
    storage_key      TEXT NOT NULL UNIQUE,
    content_type     TEXT NOT NULL,
    is_keyframe_aligned INTEGER NOT NULL DEFAULT 1,
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE,
    UNIQUE (recording_id, sequence)
);
CREATE INDEX idx_segments_camera_started ON segments(camera_id, started_at DESC);
CREATE INDEX idx_segments_recording_seq  ON segments(recording_id, sequence);

CREATE TABLE detection_events (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    recording_id    TEXT,
    segment_id      TEXT,
    occurred_at     TEXT NOT NULL,
    label           TEXT NOT NULL,
    confidence      REAL NOT NULL,
    bbox_xmin       REAL NOT NULL,
    bbox_ymin       REAL NOT NULL,
    bbox_xmax       REAL NOT NULL,
    bbox_ymax       REAL NOT NULL,
    acknowledged_at TEXT
);
CREATE INDEX idx_detection_camera_time ON detection_events(camera_id, occurred_at DESC);
CREATE INDEX idx_detection_label_time  ON detection_events(label, occurred_at DESC);

CREATE TABLE system_events (
    id          TEXT PRIMARY KEY,
    occurred_at TEXT NOT NULL,
    component   TEXT NOT NULL,
    severity    TEXT NOT NULL, -- info|warn|error
    message     TEXT NOT NULL,
    details_json TEXT
);
CREATE INDEX idx_system_events_time ON system_events(occurred_at DESC);
```

`segments` carries **two uniqueness invariants** (`0001_init.sql:36`,
`0001_init.sql:40`): `storage_key` is globally unique (one row per object in
the [storage namespace](../storage/interface.md)), and
`(recording_id, sequence)` is unique (no duplicate sequence numbers within a
recording). Either violation surfaces as `DbError::Conflict` keyed by the
storage key ([repositories.md](repositories.md)).

### Migration 0002 — face recognition

`0002_face_recognition.sql`, reproduced:

```sql
CREATE TABLE face_identities (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    description TEXT,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE TABLE face_enrollments (
    id                 TEXT PRIMARY KEY,
    identity_id        TEXT NOT NULL,
    embedding          BLOB NOT NULL,  -- f32 * 512 (little-endian), 2048 bytes
    source_storage_key TEXT,
    created_at         TEXT NOT NULL,
    FOREIGN KEY (identity_id) REFERENCES face_identities(id) ON DELETE CASCADE
);
CREATE INDEX idx_face_enrollments_identity ON face_enrollments(identity_id);

CREATE TABLE face_matches (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    identity_id     TEXT NOT NULL,
    enrollment_id   TEXT NOT NULL,
    occurred_at     TEXT NOT NULL,
    similarity      REAL NOT NULL,
    bbox_xmin       REAL NOT NULL,
    bbox_ymin       REAL NOT NULL,
    bbox_xmax       REAL NOT NULL,
    bbox_ymax       REAL NOT NULL,
    acknowledged_at TEXT,
    FOREIGN KEY (identity_id)   REFERENCES face_identities(id) ON DELETE CASCADE
    -- enrollment_id carried ON DELETE CASCADE until 0008 removed it.
);
CREATE INDEX idx_face_matches_identity_time ON face_matches(identity_id, occurred_at DESC);
CREATE INDEX idx_face_matches_camera_time   ON face_matches(camera_id, occurred_at DESC);
```

### Migration 0003 — audit log

`0003_audit.sql`, reproduced. Append-only; never pruned automatically
(`0003_audit.sql:1-2`):

```sql
CREATE TABLE audit_log (
    id           TEXT PRIMARY KEY,
    occurred_at  TEXT NOT NULL,
    actor        TEXT NOT NULL,  -- "user:<UserId>" or "system"
    action       TEXT NOT NULL,  -- e.g. "camera.create", "face.enroll"
    resource     TEXT NOT NULL,  -- e.g. "camera"
    resource_id  TEXT,
    details_json TEXT
);
CREATE INDEX idx_audit_time     ON audit_log(occurred_at DESC);
CREATE INDEX idx_audit_resource ON audit_log(resource, occurred_at DESC);
```

### Migration 0004 — recording init key

`0004_recording_init_key.sql`, reproduced:

```sql
ALTER TABLE recordings ADD COLUMN init_storage_key TEXT;
```

The recorder writes each recording's `init.m4s` once, immediately after
`recordings.start`, and sets `init_storage_key` on the row via
`RecordingRepo::set_init_key` (`falcon-stream/src/recorder.rs`). HLS then
reads the init-segment key straight from the recording instead of
reconstructing it from a media segment's key
(see [../stream/hls.md](../stream/hls.md)). Nullable because pre-0004 rows
and recordings that died before the init upload have no key.

### Migration 0005 — audio events

`0005_audio_events.sql`, reproduced below. The audio-analysis subsystem
([../cv/audio.md](../cv/audio.md)) classifies sound events per camera —
sharp sounds, alarms, glass break, speech presence — and persists one row
per accepted classification. The table is a deliberate structural twin of
`detection_events`: same id/time/label/confidence/acknowledgement shape,
same **no foreign keys at all** (D6), minus the bbox columns, which have no
meaning for a sound event.

```sql
CREATE TABLE audio_events (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    recording_id    TEXT,
    segment_id      TEXT,
    occurred_at     TEXT NOT NULL,
    label           TEXT NOT NULL,
    confidence      REAL NOT NULL,
    acknowledged_at TEXT
);
CREATE INDEX idx_audio_camera_time ON audio_events(camera_id, occurred_at DESC);
CREATE INDEX idx_audio_label_time  ON audio_events(label, occurred_at DESC);
```

Column contract, pinned:

| Column | Type | Meaning |
|---|---|---|
| `id` | `TEXT` | UUIDv7 `EventId`, canonical hyphenated (D1) — the same id the bus envelope carries and the same id `acknowledgeAudioEvent` takes ([../api/graphql.md](../api/graphql.md)) |
| `camera_id` | `TEXT NOT NULL` | source camera; plain TEXT, no FK |
| `recording_id` | `TEXT` | recording in flight when the sound was classified, when one was; nullable |
| `segment_id` | `TEXT` | segment whose audio window produced the classification, when attributable; nullable |
| `occurred_at` | `TEXT NOT NULL` | ISO-8601 instant of the sound (D2), not of the write |
| `label` | `TEXT NOT NULL` | class label; legal values are the audio classifier's vocabulary, enforced in Rust, not by `CHECK` (D5) |
| `confidence` | `REAL NOT NULL` | classifier score in `[0.0, 1.0]` |
| `acknowledged_at` | `TEXT` | operator acknowledgement instant; `NULL` = unacknowledged, exactly mirroring `detection_events.acknowledged_at` |

Both indexes mirror `detection_events`: `(camera_id, occurred_at DESC)`
serves the per-camera feed and `(label, occurred_at DESC)` serves
"every glass-break event" queries, both relying on lexicographic =
chronological order (D2).

Row type `AudioEventRow` in `types.rs` mirrors the table 1:1 with typed IDs
(`EventId`, `CameraId`, `Option<RecordingId>`, `Option<SegmentId>`), and an
`AudioRepo` follows `DetectionRepo`'s contract exactly — `insert` (plain
insert, fresh `EventId`, no conflict classification), `acknowledge`
(0 rows → `NotFound`), and a filtered `list`/`count` pair over
`AudioFilter { camera_id, label, since (>=), until (<), only_unacknowledged }`
ordered `occurred_at DESC LIMIT ? OFFSET ?`
([repositories.md](repositories.md)).

### Migration 0006 — camera zone override

`0006_camera_zones.sql`, reproduced (shipped by the S77 backend; numbered
past the reserved 0005 above):

```sql
ALTER TABLE cameras ADD COLUMN zones_json TEXT;
```

The per-camera motion-zone **runtime override**
([../api/graphql.md](../api/graphql.md) zone administration,
[../stream/recording.md](../stream/recording.md) precedence rule):

| Value | Meaning |
|---|---|
| `NULL` | zones are config-managed for this camera — the config file's `cameras.<label>.zones`, or none. The default for every row, and what `clearCameraZones` restores |
| JSON array | a `setCameraZones` write: an array of zone objects, each `{"name": String, "polygon": [[x, y], …], "sensitivity": Number?}` — exactly the serde shape of `falcon_core::ZoneConfig`, so the column and the config file speak one format. **Authoritative over the config file**, at runtime and across restarts. `[]` is a legal override meaning "no zones" (the implicit whole-frame zone) |

Access goes through `CameraRepo::get_zones` / `set_zones`
([repositories.md](repositories.md)): `get_zones` returns `NotFound` for a
missing camera, `Ok(None)` for NULL, and a loud `InvalidRow` for an
unparsable column (out-of-band edit, A2); `set_zones(None)` clears.
Validation is the **writer's** contract — the zone mutations run
falcon-core's zone validation before persisting — and the composition
root re-validates on read at chain build, aborting the chain rather than
running a zone that could never fire
([../server/wiring.md](../server/wiring.md)). Boot's config→row
reconciliation never touches this column. `cameras` rows carry the column
but `Camera` in `types.rs` deliberately does not: zones are read and
written through the dedicated repo pair, so camera CRUD can never clobber
an override it did not read.

### Migration 0007 — event footage linkage

`0007_event_footage_linkage.sql`:

```sql
ALTER TABLE face_matches ADD COLUMN recording_id TEXT;
ALTER TABLE face_matches ADD COLUMN segment_id   TEXT;

CREATE INDEX idx_detection_recording   ON detection_events(recording_id, occurred_at DESC);
CREATE INDEX idx_audio_recording       ON audio_events(recording_id, occurred_at DESC);
CREATE INDEX idx_face_match_recording  ON face_matches(recording_id, occurred_at DESC);
```

`detection_events` (0001) and `audio_events` (0005) have always carried
these two nullable columns; `face_matches` never did, so a face match could
not be resolved to video even in principle. This gives it the same shape.

Until this migration all three were, in practice, **always NULL**: the
analysis path had no way to learn where recording had got to, so it wrote
`None` unconditionally and the GraphQL fields exposing them could never be
anything else. [../core/recording-cursor.md](../core/recording-cursor.md) is
the seam that fills them; the writer allocates a segment's id when the
segment starts accumulating, so a value here can name a segment whose row
has not landed yet.

Existing rows keep NULL. There is no honest value to backfill — they were
recorded before the linkage existed, and inferring one from timestamps would
manufacture a precision the data never had.

**Deliberately no foreign keys**, matching `detection_events` and
`audio_events`: the two planes are not transactionally coupled, retention
deletes segments long before the events that named them, and an event must
outlive its footage rather than be cascaded away with it. A reference here
is a hint to resolve, never a guarantee of existence — consumers must
tolerate a dangling id (A-numbers below).

The indexes exist because "what happened during this recording" is the
query the linkage was added to serve, and without them it is a full scan.

### Migration 0008 — an enrollment reference is a hint

`0008_face_match_enrollment_is_a_hint.sql` rebuilds `face_matches` to drop
the `ON DELETE CASCADE` that 0002 put on `enrollment_id`.

That cascade was inert while nothing deleted an enrollment. The
`deleteFaceEnrollment` mutation makes it reachable, and because every pool
enables `foreign_keys` (`falcon-db/src/pool.rs`), dropping one enrollment
would silently delete every match it ever produced.

That inverts the mutation's purpose. Removing a mis-cropped enrollment is a
correction to *future* matching; the matches already recorded are history,
and erasing a person's recorded appearances is `deleteFaceIdentity`'s job,
asked for deliberately — so **that** cascade is unchanged.

`enrollment_id` therefore becomes what `recording_id` and `segment_id`
already are after 0007: a hint to resolve, never a guarantee the referent
still exists. It stays `NOT NULL` — which enrollment produced a match
remains true after that enrollment is deleted — but the reference may now
dangle instead of taking the match with it. SQLite cannot drop a foreign key
in place, so the table is rebuilt and its three indexes recreated; nothing
references `face_matches`, so the drop and rename touch nothing else.

### Migration 0010 — chunks and the fragment byte-range index

`0010_chunked_storage.sql` (adr/0008, adr/0036) adds `chunks` (primary key
`storage_key`; `recording_id` → `recordings` cascade; `camera_id`,
`started_at`, `ended_at`, `size_bytes`, `state` ∈ {`open`, `sealed`}) with
partial indexes for retention (sealed, by camera and `ended_at`), eviction
(sealed, by `ended_at`) and boot recovery (open). `segments` is rebuilt: a
row is one fragment, `storage_key` is its chunk's key (FK → `chunks`,
`ON DELETE CASCADE`) and no longer unique, and the new `byte_offset` plus
`size_bytes` locate its bytes; `UNIQUE (storage_key, byte_offset)`. Every
legacy segment becomes a sealed one-fragment chunk at offset 0 (its
`ended_at` approximated by its start). Retention deletes `chunks` rows; the
fragments follow. The PostgreSQL twin alters `segments` in place rather
than rebuilding it, to the same constraints; `byte_offset` is its last
column there, which no query depends on.

### Migrations 0011–0012 — masks and review items

`0011_camera_masks.sql` adds `cameras.masks_json`, the analysis-mask
override with the same precedence as `zones_json` (0006).
`0012_review_items.sql` (adr/0038) adds `review_items`: analysis upserts
`severity`, `ended_at` (`NULL` while open), `labels_json` and `zones_json`
(sorted string arrays); `acknowledged_at`, `bookmarked_at` and
`false_positive_at` are the reviewer's and no upsert touches them. Indexed
by `started_at` and `(camera_id, started_at)`. `detection_events` gains an
indexed `review_item_id`, `NULL` for detections no item grouped.

### Migration 0013 — identity

`0013_identity.sql` (adr/0005, adr/0039) adds accounts and what hangs off
them. `users`: `username` lowercased and `UNIQUE` (so uniqueness is
case-insensitive), `password_hash` (argon2id PHC string, `NULL` for an
OIDC-only account), `role` ∈ {`viewer`, `operator`, `admin`},
`all_cameras`, `disabled`, and an optional (`oidc_issuer`, `oidc_subject`)
link, `UNIQUE` as a pair. `camera_grants` (`user_id`, `camera_id`) is the
per-camera grant set. `sessions` (`transport` ∈ {`cookie`, `bearer`},
`expires_at`) and `api_tokens` (`name`, space-separated `scopes`, optional
`expires_at`) store only the hex SHA-256 of their secret (`token_hash`,
`UNIQUE`): the secret is 256 random bits, so a fast hash is enough and a
leaked table holds nothing a client can present.

### Migration 0014 — alerts

`0014_alerts.sql` (adr/0004, adr/0072, [server/alerts](../server/alerts.md))
adds alerting. `alert_rules`: a user's filters as JSON arrays
(`cameras_json`, `labels_json`, `zones_json`, `severities_json`,
`arming_modes_json`; empty matches everything), `cooldown_seconds`, and
quiet hours as three nullable integers set together. `alert_channels`:
`kind` ∈ {`webhook`, `unified_push`}, `url`, and a webhook's HMAC `secret`
stored as written, because signing needs the key. `alert_arming` is one
row (`CHECK (id = 1)`), absent until first set, which reads as away with
no schedule. `alert_notifications`: `UNIQUE (user_id, review_item_id)` is
the dedup (a test's `NULL` item never collides); `rule_id`, `camera_id`
and `review_item_id` carry no FK. Indexed by `(rule_id, camera_id,
created_at)` for cooldown. `alert_deliveries` is the outbox, one row per
notification and channel: `state` ∈ {`pending`, `delivered`, `failed`},
`attempts`, `next_attempt_at` (also the claim lease), `last_error`;
indexed by `(state, next_attempt_at)`.

### Migration 0015 — recording tiers

`0015_recording_tiers.sql` (adr/0044, [stream/retention](../stream/retention.md))
adds `chunks.motion` (the motion gate saw motion in the chunk) and
`chunks.tier` ∈ {`pending`, `continuous`, `event`, `discard`}, default
`pending`; existing chunks become `continuous` with motion. Indexed by
`(camera_id, tier, ended_at)` over sealed chunks. `cameras.recording_json`
is the API's recording-settings override, `NULL` for the config file's.
### Migration 0016 — runtime configuration

`0016_runtime_config.sql` (adr/0046) makes a camera its row. `cameras`
gains `settings_json` (`falcon_core::CameraSettings` as JSON; `NULL`
reads as the defaults), `credentials_sealed` (`BLOB`/`BYTEA`: username and
password sealed by falcon-storage's `CredentialSealer`; `NULL` is
anonymous) and `config_revision` (`NOT NULL DEFAULT 1`), which every
configuration write bumps — `update`, `update_record`, `set_zones`,
`set_masks`, `set_recording` — and `set_state` never does, so the server's reconciler
rebuilds exactly the chains whose configuration changed. With no config
file beneath them (adr/0047), `NULL` `zones_json`/`masks_json` now mean
none, and `update_record` writes an empty list as `NULL`.
`CameraRepo::get_record`/`create_record`/`update_record` read and write
all of it in one statement; `update_record` writes only while the stored
`config_revision` is still the record's, and a stale one is a `Conflict`
that writes nothing. `config_revisions` is the reconciler's poll.

`runtime_settings` is one row (`CHECK (id = 1)`), absent until first
saved, which reads as the defaults at revision 0: `document`
(`falcon_core::RuntimeSettings` as JSON), `revision`, `updated_at`.
`SettingsRepo::put` replaces it only while the stored revision is the one
the writer read (`UPDATE … WHERE revision = $expected`, or an `INSERT`
for revision 0); anything else is `DbError::Conflict`.

### Migration 0017 — camera groups

`0017_camera_groups.sql` (adr/0049) adds `camera_groups` (`name`
`UNIQUE`, `position` ordering the groups, ties by name),
`camera_group_members` (`group_id`, `camera_id`, `position` ordering the
members; a camera may sit in several groups; indexed by `camera_id`) and
`camera_group_grants` (`user_id`, `group_id`; indexed by `group_id`). A
group grant is never expanded into `camera_grants`: an account's cameras
are the union of its camera grants and its granted groups' current
members, read at each check. `alert_rules` gains `camera_groups_json`
(`NOT NULL DEFAULT '[]'`), the groups a rule is scoped to beside
`cameras_json`.

### Migration 0018 — data keys

`0018_data_keys.sql` (adr/0051, [storage/encryption](../storage/encryption.md))
adds `data_keys`: `id` (32 hex characters, named in every sealed
payload), `scope` (a camera id or `system`), `day` (UTC `YYYY-MM-DD`),
`kek_id` (the wrapping master key's fingerprint), `wrapped`
(`BLOB`/`BYTEA`), `created_at`; `UNIQUE (scope, day)`, indexed by
`kek_id`. No FK: a removed camera's footage still needs its keys.
`DataKeyRepo::insert_or_get` is `ON CONFLICT (scope, day) DO NOTHING`
then a read, so racing writers share one key; `rewrap` updates only while
`kek_id` is still the old key's.

### Migration 0019 — store identity

`0019_store_identity.sql` (adr/0061, [storage/identity](../storage/identity.md))
adds `database_identity`, one row (`CHECK (id = 1)`) holding the database's
own `uuid`, written when first read, and `stores`: `id`, `location`
(`UNIQUE`), the last completed open (`open_sequence`, `open_id`,
`opened_at`; all `NULL` until there is one), the claim of the process
opening it (`claim_id`, `claimed_at`), and `created_at`.
`StoreIdentityRepo::complete_open` updates only under the claim that holds
the row, and a claim replaces another only once that one is stale.

### Migration 0020 — replication outbox

`0020_replication_outbox.sql` (adr/0063, [storage/redundancy](../storage/redundancy.md))
adds `replication_targets`, one row per configured replica: `target` (its
store location), `store_id` (the store its backfill last covered, `NULL`
until one finishes) and `created_at`; and `replication_tasks`, the one
pending operation per target and object (`PRIMARY KEY (target,
storage_key)`): `op` (`copy`/`delete`), `backfill`, `queued_at`,
`next_attempt_at` (also the lease of a running attempt), `attempts`,
`version` and `last_error`. Replacing an operation raises `version`, so an
attempt already running cannot settle the newer one.

### Migration 0021 — retention holds

`0021_retention_holds.sql` (adr/0064, [stream/retention](../stream/retention.md))
adds `retention_holds`: `camera_id`, then either `review_item_id` or a range
(`started_at`, `ended_at`), `created_by` and `created_at`. A held review
item's span is read from `review_items` at each check, never copied. The row
an export job writes also sets `export_id` and `expires_at`, the end of the
lease the job renews. `CHECK`s keep each pair together.

### Migration 0022 — stills

`0022_stills.sql` (adr/0065, [cv/pipeline](../cv/pipeline.md)) adds
`stills`, one row per stored JPEG: `kind` (`snapshot`/`thumbnail`/
`preview`), `review_item_id` and `label` (`NULL` for a preview),
`started_at`/`ended_at`, `width`/`height`, `tiles_json` (a preview's tile
size, columns and tile times), `storage_key` (`UNIQUE`) and `size_bytes`.
The row is written before its object and deleted after it.

### Migration 0023 — eviction order

`0023_eviction_order.sql` (adr/0066, [stream/retention](../stream/retention.md))
adds `idx_chunks_eviction`, a partial index of sealed chunks on whether the
tier is `event`, then `ended_at`: the order a full store gives footage up in.
`size_bytes` makes it covering for the total of stored footage.

### Migration 0024 — low-latency HLS by default

`0024_llhls_default.sql` (adr/0068) sets `llhls` in every stored
`cameras.settings_json`: the document spells out every setting, so the old
default was stored as if chosen.

### Migration 0025 — review search

`0025_review_search.sql` (adr/0069) adds what search filters review items by.
`review_item_labels` (`label`, and `score`, the best confidence a track of it
had, `NULL` when unknown) and `review_item_zones` (`zone`) mirror
`labels_json` and `zones_json`, replaced with them in one transaction.
`user_reviews` (`user_id`, `review_item_id`, `reviewed_at`) is one user's own
reviewed mark. `face_matches` gains an indexed `review_item_id`, the item its
camera had open. All but `user_reviews` are filled for existing rows; a stored
match joins an item last seen under 30 s before it, the default review gap.

### Migration 0026 — motion activity

`0026_activity_buckets.sql` (adr/0070, [cv/pipeline](../cv/pipeline.md))
adds `activity_buckets`, keyed by `camera_id` and `bucket`: whole 10 s
buckets since the Unix epoch, a number rather than a timestamp so that a
coarser series is integer division. `motion_area` is the largest share of the
unmasked frame that moved, `labels_json` a sorted array of the objects
active. `has_footage` is false until the retention sweep has found the row's
sealed chunk, and again if that chunk is deleted while an open one may cover
the row; a partial index lists the rows where it is false.

### Migration 0027 — fault alerts

`0027_fault_alerts.sql` (adr/0072, [server/alerts](../server/alerts.md))
lets a rule answer to system faults. `alert_rules` gains `triggers_json`
(default `["review_item"]`, what every rule did before),
`faults_follow_arming`, `camera_offline_seconds` and
`replication_lag_seconds`. `alert_notifications` gains `trigger_kind`
(`NULL` for a test) and `fault_key`, which names one occurrence of a fault:
`UNIQUE (user_id, fault_key)` is its dedup. The cooldown index becomes
`(rule_id, trigger_kind, camera_id, created_at)`.

### Migration 0028 — face enrollment reset

`0028_face_enrollment_reset.sql` (adr/0073, [cv/face](../cv/face.md)) deletes
every row of `face_enrollments`: their embeddings were made without
alignment. Identities and `face_matches` stay.

### Migration 0029 — face sightings

`0029_face_sightings.sql` (adr/0074, [cv/face](../cv/face.md)) adds
`face_sightings`, one row per tracked person who showed a face, with `label`
(`known`, `unknown`, `cant_tell`) and an `identity_id` set only when known;
deleting an identity resets its sightings to `cant_tell`. It holds no
biometrics. `face_sighting_items` links a sighting to every review item its
person was in view during. `review_item_id` is only the one open when the face
was first seen: `NULL` if none was, and it stays `NULL` when a later item is
linked.
`unassigned_faces` holds the faces kept to enroll people from:
`embedding` and `thumbnail` are sealed under the camera's data key, and rows
expire.

### Migration 0030 — camera leases

`0030_camera_leases.sql` (adr/0075) adds `replicas`, the servers sharing the
database (`address` is where the others reach one), and `camera_leases`, the
one that records each camera (`holder`). Both end at `expires_at`, in
milliseconds by the database's clock. `chunks.writer` is the server writing
an open chunk, `NULL` where a database has one server. SQLite has the tables
and leaves them empty.

### Migration 0031 — licence plates

`0031_license_plates.sql` (adr/0080, [cv/pipeline](../cv/pipeline.md#licence-plates))
adds `detection_events.plate`, the text that was read, on rows labelled
`license_plate` and `NULL` on every other. A row that has it is deleted once
its `segment_id` names no stored segment; a partial index lists such rows for
the retention sweep.

### Migration 0032 — thumbnail embeddings

`0032_still_embeddings.sql` (adr/0081, [cv/search](../cv/search.md)) adds
`still_embeddings`, one row per thumbnail CLIP embedded: `model` is the
SHA-256 of the image model, and `embedding` its little-endian f32s, sealed
under the camera's data key whenever the thumbnail is, or `NULL` for a picture
that does not decode. A partial index walks the thumbnails newest first.

### Migration 0033 — thumbnail descriptions

`0033_still_descriptions.sql` (adr/0083, [cv/descriptions](../cv/descriptions.md))
adds `still_descriptions`, one row per thumbnail the model was asked about:
`description` is its sentence in UTF-8, sealed under the camera's data key
whenever the thumbnail is, or `NULL` for a picture there is nothing to say of.

### FK / cascade map

| Table | FK | On camera delete… |
|---|---|---|
| `recordings.camera_id` → `cameras` | `ON DELETE CASCADE` | recordings rows go |
| `chunks.recording_id` → `recordings` | `ON DELETE CASCADE` | …and their chunk rows go (transitively) |
| `segments.recording_id` → `recordings`, `segments.storage_key` → `chunks` | `ON DELETE CASCADE` | …and their segment (fragment) rows go (transitively) |
| `segments.camera_id` | **no FK** (denormalized query column) | — |
| `detection_events` | **no FKs at all** (`camera_id`, `recording_id`, `segment_id` are plain TEXT) | detection events **survive**, but for licence plates, which go at the next retention sweep |
| `face_matches.recording_id` / `.segment_id` | **no FK** (0007, plain TEXT) | face matches **survive**, keeping a now-dangling reference |
| `audio_events` | **no FKs at all** (same three columns, same reason) | audio events **survive** |
| `review_items` | **no FKs at all** (same reason) | review items **survive** |
| `stills` | **no FKs at all** | stills survive until the next retention sweep, which deletes their objects and rows |
| `still_embeddings.still_id` → `stills` | `ON DELETE CASCADE` | (still delete) its embedding goes |
| `still_descriptions.still_id` → `stills` | `ON DELETE CASCADE` | (still delete) its description goes |
| `review_item_labels`, `review_item_zones`, `user_reviews` → `review_items` | `ON DELETE CASCADE` | (nothing deletes review items) |
| `user_reviews.user_id` → `users` | `ON DELETE CASCADE` | (user delete) that user's reviewed marks go |
| `face_matches.review_item_id` | **no FK** (0025, plain TEXT) | (nothing deletes review items) |
| `activity_buckets` | **no FKs at all** (analysis may write a moment after the delete) | rows go in the same transaction; a later one goes at the next retention sweep |
| `retention_holds.camera_id` → `cameras` | no action | the delete is **refused** while a hold stands (`DbError::Held`) |
| `retention_holds.review_item_id` → `review_items` | no action | (nothing deletes review items) |
| `face_enrollments.identity_id` → `face_identities` | `ON DELETE CASCADE` | (identity delete) enrollments go |
| `face_matches.identity_id` → `face_identities` | `ON DELETE CASCADE` | (identity delete) match history goes |
| `face_matches.enrollment_id` | **no FK** (0008, plain TEXT) | (enrollment delete) matches **survive**, keeping a now-dangling reference |
| `face_sightings`, `face_sighting_items` | **no FKs at all** (an item's row may be written after the link) | sightings survive |
| `unassigned_faces.camera_id` → `cameras` | `ON DELETE CASCADE` | kept faces go |
| `face_matches.camera_id` | **no FK** | face matches survive camera deletion |
| `camera_grants.camera_id` → `cameras`, `.user_id` → `users` | `ON DELETE CASCADE` | the grant goes with either |
| `camera_group_members.camera_id` → `cameras`, `.group_id` → `camera_groups` | `ON DELETE CASCADE` | the membership goes with either; the group stays |
| `camera_group_grants.group_id` → `camera_groups`, `.user_id` → `users` | `ON DELETE CASCADE` | the group grant goes with either |
| `camera_leases.camera_id` → `cameras` | `ON DELETE CASCADE` | the lease goes |
| `sessions.user_id`, `api_tokens.user_id` → `users` | `ON DELETE CASCADE` | (account delete) its sessions and tokens go |
| `alert_rules`, `alert_channels`, `alert_notifications` `.user_id` → `users` | `ON DELETE CASCADE` | (account delete) its rules, channels and notifications go |
| `alert_notifications.rule_id`, `.camera_id`, `.review_item_id` | **no FK** | notifications survive their rule, camera and review item |
| `alert_deliveries.notification_id` → `alert_notifications`, `.channel_id` → `alert_channels` | `ON DELETE CASCADE` | deliveries go with their notification or channel |
| `system_events`, `audit_log` | none | survive everything |

Consequences, deliberate (D6): deleting a camera erases its recording and
segment **rows** (the DB index) but leaves detection history, audio events,
face matches, system events, and audit entries pointing at a now-dangling `camera_id` —
events are historical record, not owned children. The cascade also does
**not** touch object storage: segment bytes become orphans until a
storage-side sweep; the two planes are allowed to diverge
([architecture.md](../architecture.md), [../stream/retention.md](../stream/retention.md)).

### Row types and codecs (`types.rs`)

Structs mirror tables 1:1 with typed IDs: `Camera`, `Recording`, `Segment`,
`DetectionEventRow`, `AudioEventRow`, `FaceIdentity`, `FaceEnrollment`,
`FaceMatchRow`, `SystemEventRow`, `AuditLogEntry`. String enums with `as_str`/`parse`
pairs: `RecordingStatus` (`active|completed|failed`, `types.rs`),
`SystemEventSeverity` (`info|warn|error`, `types.rs`). The `cameras.state`
column stores the canonical `falcon_core::CameraState`
(`disabled|connecting|healthy|degraded|unhealthy`) encoded through the
free-function codec `camera_state_as_db_str` / `parse_camera_db_state`
(`types.rs`), not a parallel DB enum (cross-ref
[../core/event-bus.md](../core/event-bus.md)).

**Embedding codec** (`types.rs:198-223`): `encode_embedding` writes each
`f32` as **little-endian** bytes; a 512-dim embedding is exactly
**2048 bytes** (asserted at `types.rs:234`). `decode_embedding` rejects
blobs whose length is not a multiple of 4 but accepts *any* multiple of 4 —
the 512-dim length is a convention enforced by the writer (the CV
pipeline), not by the column or the codec (D7).

## Decisions

- **D1 — UUIDv7 as TEXT.** Time-ordered IDs give free recency locality in
  the primary-key B-tree; TEXT (vs BLOB) keeps rows greppable in `sqlite3`.
  Rejected: integer autoincrement (leaks counts, complicates merge/import).
- **D2 — ISO-8601 TEXT timestamps.** `SqlTimestamp` (`falcon-db/src/time.rs`) writes
  fixed-width RFC 3339 in UTC with nine fractional digits, so string order =
  time order makes every `(x, occurred_at DESC)` index work
  without conversion.
- **D3 — Bbox as four REAL columns.** Filterable/indexable without JSON
  functions; the shape is fixed forever at 4 floats.
- **D4 — Dual uniqueness on `segments`.** `(storage_key, byte_offset)`
  UNIQUE (since 0010; `storage_key` alone before) makes the object-plane
  join injective; `(recording_id, sequence)` UNIQUE makes
  recorder crash-replays of the same sequence a detectable conflict rather
  than a silent duplicate.
- **D5 — Enum validity lives in Rust, not `CHECK`.** One source of truth
  for legal values (`types.rs`), and an unknown string read back is a loud
  `DbError::InvalidRow` instead of an un-insertable row during rollout.
- **D6 — Deliberate loose coupling for event tables.** `detection_events`
  and `audio_events` have no FKs and `segments.camera_id` /
  `face_matches.camera_id` are
  FK-free denormalized columns: events must survive entity deletion and
  event ingest must never fail because a camera was deleted mid-flight.
- **D7 — Embedding BLOB is convention-typed.** The column accepts any
  multiple-of-4 length; dimension (512) is pinned by the ArcFace model
  ([../cv/face.md](../cv/face.md)), and a schema `CHECK(length(embedding) = 2048)`
  would hard-code a model detail into a migration.

## Assumptions

- **A1** — `PRAGMA foreign_keys = ON` is set on every connection
  ([repositories.md](repositories.md)); the cascade map above is void
  without it.
- **A2** — All writers go through the repositories, so enum strings, UUID
  formats, and embedding lengths are valid by construction; `InvalidRow` on
  read indicates corruption or out-of-band writes.
- **A3** — The object plane and this schema may diverge in either direction
  at any time (crash between storage write and row insert, or between row
  delete and blob delete); consumers treat `storage_key` as a hint to be
  verified, not a guarantee.
- **A4** — Audio-event `label` strings come from one classifier vocabulary
  at a time; a vocabulary change is a data-compatibility event handled the
  same way detection labels are — old rows keep their old strings and
  nothing rewrites history.

## Current deviations

None. *(V3 was discharged by S68: migration `0005_audio_events.sql`, the
`AudioEventRow` type, and the `AudioRepo`/`AudioFilter` contract shipped
with the audio-analysis slice ([../cv/audio.md](../cv/audio.md)). Number
retired, never reused.)*
