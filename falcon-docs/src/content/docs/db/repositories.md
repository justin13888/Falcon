---
title: "Database pool and repositories"
status: draft
---

**Owns:** `falcon-db/src/pool.rs`, `falcon-db/src/error.rs`, `falcon-db/src/repositories.rs`, `falcon-db/src/repositories/*.rs`
**Related:** [schema.md](schema.md) (tables and invariants), [../stream/recording.md](../stream/recording.md) and [../stream/retention.md](../stream/retention.md) (main writers), [../api/graphql.md](../api/graphql.md) (main reader), [../configuration.md](../configuration.md) (`DatabaseConfig`).

## Purpose

One `Pool` wrapper keeps sqlx types out of the rest of the workspace and
applies SQLite pragmas in a single place; seven per-aggregate repository
traits (with `Sqlx*` impls and auto-generated mocks) are the only way rows
are read or written. The `Repositories` bundle hands the whole set to the
composition root as one value.

## Design

### Backends

`database.url`'s scheme picks the backend (adr/0006): `sqlite:` for a
single node, `postgres://` or `postgresql://` for HA; anything else is
`DbError::UnsupportedUrl`. `Pool::backend()` reports which.

Each `Sqlx*` repository is **one** implementation for both (adr/0037). A
method writes its SQL once with `$N` placeholders, which both drivers
accept, and runs it through `on_pool!`, which compiles the body once per
backend; rows decode through one function generic over `row::DbRow`. Only
the event journal branches on the backend: its append (PostgreSQL takes an
advisory lock so appends commit in `seq` order), its prune (PostgreSQL
raises the high-water mark in the same statement), and its high-water mark
read. PostgreSQL
stores every value in SQLite's form (TEXT ids and timestamps, timestamps
`COLLATE "C"`), so ordering and round-trips match; [schema.md](schema.md)
has the column mapping.

The repository contract suite runs every repository test on both backends:
a repository's test module lists its `async fn(Pool)` tests in
`contract_tests!` (`falcon-db/src/testing.rs`), which runs each as
`tests::sqlite::name` on a fresh SQLite file and `tests::postgres::name` on
a fresh PostgreSQL database, one per test. The databases share one server
per nextest run, which the setup script `.config/nextest/postgres-server.sh`
starts with the `docker` or `podman` CLI in a container with no network,
reached through a unix socket in a per-run directory under the target dir:
no TCP port is published, so concurrent runs and tests cannot race for one.
The PostgreSQL half fails rather than skips without that server (e.g. under
`cargo test`). `.config/nextest.toml` runs at most four of its tests at once.

### `Pool` on SQLite

`Pool::connect(&DatabaseConfig)` opens a `sqlx::SqlitePool` with, pinned:

| Setting | Value |
|---|---|
| `journal_mode` | `WAL` (`pool.rs:30`) |
| `synchronous` | `NORMAL` (`pool.rs:41`) — a commit does not fsync; the WAL is synced at checkpoints, and boot chunk recovery bounds what a power loss can roll back (D1) |
| `foreign_keys` | `ON` (`pool.rs:41`) — the cascade map in [schema.md](schema.md) depends on this |
| `busy_timeout` | 5 s (`pool.rs:42`) |
| `wal_autocheckpoint` | `database.wal_autocheckpoint_pages`, default **1000** pages (~4 MB) — stated, not inherited from SQLite's implicit default (D9) |
| `journal_size_limit` | `database.journal_size_limit_bytes`, default **67108864** (64 MiB) — caps the `-wal` file after a checkpoint, which otherwise never shrinks (D9) |
| statement logging | demoted to `Debug` (`pool.rs:45`) |
| `max_connections` | `DatabaseConfig::max_connections`, default **16** (`falcon-core/src/config.rs:465`) |
| `acquire_timeout` | 10 s (`pool.rs:49`) |

`Pool::connect` finishes with an **unconditional boot-time integrity
check**: `PRAGMA quick_check(1)` must return the single row `ok`, else
connect fails with `DbError::IntegrityCheck { detail }` and startup aborts
(D — below). There is deliberately no config flag: the metadata database
stays small (segment bytes live in object storage; writes arrive at
~0.5 Hz per camera, [../architecture.md](../architecture.md) D3), so the
check costs milliseconds, and an escape hatch would be an unnecessary knob.

### `Pool` on PostgreSQL

`max_connections` and the 10 s `acquire_timeout` as above, statement
logging at `Debug`, and nothing else pinned: durability, checkpoints and
integrity are the server's. TLS follows the URL's `sslmode` (rustls with the
platform's root certificates). `checkpoint_truncate` and the shutdown
checkpoint do nothing.

### Both

`Pool::migrate` runs the backend's migrations **embedded at compile time**
via `sqlx::migrate!("./migrations/sqlite")` or
`sqlx::migrate!("./migrations/postgres")` — the binary carries its schema;
no migration files ship alongside it. On PostgreSQL sqlx holds an advisory
lock while migrating, so replicas booting together apply each migration
once. `Pool::connect_in_memory_for_tests` builds a migrated
`sqlite::memory:` pool with `max_connections: 1`. The raw sqlx pool is
`pub(crate)` only; connect-time tracing sanitizes the URL by stripping the
query string and the userinfo's password.

### `DbError` taxonomy

`error.rs:4-27`:

| Variant | Meaning |
|---|---|
| `Connect(sqlx::Error)` | Pool open failed. |
| `UnsupportedUrl { url }` | `database.url` names neither backend; `url` is sanitized. |
| `Migrate(MigrateError)` | Migration run failed. |
| `IntegrityCheck { detail }` | Boot-time `quick_check` found corruption; the message points at the backup-restore runbook and notes that object-storage bytes are unaffected. |
| `NotFound { entity, id }` | A mutation matched zero rows. |
| `Conflict { entity, key }` | Unique-constraint violation. |
| `InvalidRow { entity, source }` | Row decoded from the database is malformed (bad UUID, unknown enum string, bad embedding blob, bad JSON). |
| `InUse { path }` | Another server holds the SQLite database's lock file (adr/0075). |
| `InstanceLock { .. }` | The lock file could not be opened or locked. |
| `Sqlx(sqlx::Error)` | Everything else, `#[from]`. |

`DbError::from_sqlx(entity, key, err)` (`error.rs:32-42`) classifies: if the
error is a database error with `is_unique_violation()` it becomes
`Conflict { entity, key }`, otherwise it passes through as `Sqlx`.

### Cross-repository conventions

- **NotFound only from mutations.** UPDATEs that must hit a row check
  `rows_affected() == 0` and return `NotFound`; point reads return
  `Option`; list reads return possibly-empty `Vec`s. DELETEs are
  idempotent — deleting a missing row is `Ok(())`.
- **Conflict mapping where uniqueness is contractual.** `from_sqlx` is
  applied only on inserts/updates that can legitimately collide (camera id,
  segment storage_key / (recording_id, sequence), face identity name); event
  inserts use freshly generated UUIDv7 ids where a collision is a bug, not
  a domain outcome.
- **u64 ↔ i64 saturation.** SQLite integers are i64; `Segment.sequence` and
  `size_bytes` are written with `i64::try_from(x).unwrap_or(i64::MAX)`
  (`segment.rs:76`, `segment.rs:79`) and read back with
  `u64::try_from(x).unwrap_or(0)` (`segment.rs:215`, `segment.rs:218`);
  `count` clamps to 0 (`detection.rs:148`). No error paths for range.
- **Server-side `updated_at`.** Repos stamp `Timestamp::now()` inside the update
  statement themselves (`camera.rs:67`, `camera.rs:129`, `face.rs:97`);
  callers cannot forge modification times.
- **Dynamic filters via `QueryBuilder`** with bound parameters, never
  string interpolation (`detection.rs:99-121`, `system_event.rs:75-85`,
  `audit.rs:76-87`).
- Every trait is `mockall::automock`'d under the `mocks` feature; the
  bundle re-exports `Mock*Repo` types (`repositories.rs:29-42`).

### Per-repository contracts

**`CameraRepo`** (`repositories/camera.rs:16-28`)

| Method | Contract |
|---|---|
| `create` | Insert; duplicate id → `Conflict("camera")` (`camera.rs:61`). |
| `update` | Full-row update, server-side `updated_at`; 0 rows → `NotFound` (`camera.rs:81-86`). |
| `delete` | Idempotent; cascades recordings → chunks → segments rows ([schema.md](schema.md)). Footage under a retention hold → `Held`, nothing deleted (adr/0064). |
| `get` | `Option<Camera>`. |
| `list` | `ORDER BY name ASC` (`camera.rs:115`). |
| `set_state` | Updates `state`/`state_detail` + server-side `updated_at`; no such camera → `NotFound`. `false`, and nothing written, while another replica holds the camera's lease (adr/0075). |
| `get_zones` | The `zones_json` motion-zone override ([schema.md](schema.md) migration 0006): missing camera → `NotFound`; NULL → `Ok(None)` (config-managed); unparsable JSON → `InvalidRow`. |
| `set_zones` | Writes (`Some`) or clears (`None`) the override + server-side `updated_at`; 0 rows → `NotFound`. Validation is the caller's contract (the zone mutations, [../api/graphql.md](../api/graphql.md)). |
| `get_masks` / `set_masks` | The `masks_json` analysis-mask override (migration 0011, adr/0038), with `get_zones` / `set_zones`' contract; neither touches the other's column. |

**`RecordingRepo`** (`repositories/recording.rs:16-36`)

| Method | Contract |
|---|---|
| `start` | Generates a fresh `RecordingId`, inserts with `status='active'`, returns the row (`recording.rs:53-75`). |
| `end` | Sets `ended_at` + status; 0 rows → `NotFound` (`recording.rs:90-95`). |
| `get` | `Option<Recording>`. |
| `list_for_camera` | `ORDER BY started_at DESC LIMIT ? OFFSET ?` (`recording.rs:117-124`). |
| `list_active` | `WHERE status = 'active'`, no ordering guarantee (`recording.rs:130-138`). |
| `set_init_key` | Sets `init_storage_key` ([schema.md](schema.md) migration 0004); 0 rows → `NotFound` (`recording.rs:104-117`). |

**`SegmentRepo`** (`repositories/segment.rs`): a row is one fragment of
a chunk — its chunk's `storage_key`, `byte_offset` and stored `size_bytes`
(adr/0036).

| Method | Contract |
|---|---|
| `insert` | Duplicate `(storage_key, byte_offset)` or `(recording_id, sequence)` → `Conflict("segment")`; a fragment whose chunk row is missing is refused; u64 saturation on write. |
| `delete` | Idempotent. |
| `get` | `Option<Segment>`. |
| `list_for_chunk` | A chunk's fragments, `ORDER BY byte_offset` — what crash recovery reconciles against the chunk's surviving bytes. |
| `delete_for_chunk_from` | Drops a chunk's fragment rows at or after a byte offset — the ones recovery found were never durably written. |
| `get_by_recording_and_sequence` | `Option<Segment>` by the unique `(recording_id, sequence)` pair — the HLS segment handler's fetch fallback, resolving `?rec=`-addressed URIs at any playback depth ([stream/hls](../stream/hls.md) D8). |
| `list_for_recording` | `ORDER BY sequence ASC`. |
| `list_for_camera_in_window` | `started_at ∈ [from, to)` (half-open), `ORDER BY started_at ASC LIMIT ? OFFSET ?` — the timeline page feed and the VOD playlist generator's query ([stream/hls](../stream/hls.md)). |

**`ChunkRepo`** (`repositories/chunk.rs`): a row is a chunk object,
`open` while its recorder appends and `sealed` once uploaded.

| Method | Contract |
|---|---|
| `open` | Inserts an `open` row before the chunk's spool entry exists, so recovery can attribute every spooled byte. |
| `seal` | Marks an uploaded chunk `sealed` with its end, size and motion mark. |
| `get` | `Option<Chunk>`. |
| `list_open` | Chunks still `open`, each with whether its writer is this server, another that is running, or one that is gone — what boot recovery and the runtime chunk sweep reconcile. |
| `list_sealed_in_tier` | One camera's **sealed** chunks of one retention tier that ended before a cutoff, oldest first — the retention sweep's feeds ([stream/retention](../stream/retention.md), adr/0044). A held chunk is listed only to be tiered, never to expire (adr/0064). |
| `set_tier` | Sets a chunk's retention tier. |
| `motion_between` | Whether a camera has a sealed chunk with motion overlapping a span — motion mode's pre- and post-roll. |
| `tiered_bytes` | A camera's tiered sealed bytes, against its quota; a chunk awaiting its tier is not counted. |
| `list_quota_candidates` | A camera's tiered sealed chunks, non-event before event, oldest first — the quota's feed; never a held one. |
| `list_eviction_candidates` | Every camera's sealed chunks, non-event before event, oldest end first — eviction's feed (adr/0066), read in index order; an open or held chunk is never evicted. |
| `sealed_bytes`, `held_bytes` | Every camera's sealed bytes, the footage stored; the part a hold pins. |
| `writes_between` | Each camera's sealed chunks, bytes and span, for chunks that ended in a stretch of time — what the write rate is measured from. |
| `is_held` | Whether an active hold pins the chunk, asked just before each deletion. |
| `delete` | Deletes the chunk, by cascade its fragment rows, and the activity rows its camera has no other chunk for, in one transaction; those a chunk still open may cover go back to the sweep (adr/0070). |

**`ActivityRepo`** (`repositories/activity.rs`, migration 0026, adr/0070):
the motion-activity series, one row per camera and 10 s bucket.

| Method | Contract |
|---|---|
| `upsert` | Inserts a bucket or merges into it: the larger `motion_area`, both label sets. |
| `series` | A range at a multiple of 10 s, aligned to the Unix epoch. Each bucket holds the maximum area and every label of the rows in it; grouped in SQL. |
| `settle` | Judges rows no sweep has checked: marks those a sealed chunk covers, deletes those no chunk does, leaves those under an open one. |

**`EmbeddingRepo`** (`repositories/embedding.rs`, migration 0032, adr/0081):
the CLIP embeddings of thumbnails, as bytes the caller sealed or did not.

| Method | Contract |
|---|---|
| `list_missing` | Thumbnails a model has not embedded, newest first, by keyset. |
| `put` | Stores an embedding in place of any the still has, or that the model cannot embed it; `false` when the still is gone. |
| `list` | One model's embeddings for a set of cameras and a stretch of time, newest first, by keyset. |

**`DescriptionRepo`** (`repositories/description.rs`, migration 0033, adr/0083):
what thumbnails show, in a sentence each, as bytes the caller sealed or did
not.

| Method | Contract |
|---|---|
| `list_missing` | Review items' thumbnails without a description, newest first, by keyset. |
| `put` | Stores a description in place of any the still has, or that there is nothing to say of it; `false` when the still is gone. |
| `for_items` | The descriptions of a set of review items, one at most for each. |

**`HoldRepo`** (`repositories/hold.rs`, migration 0021, adr/0064): the
predicate that decides what a hold pins (`held_chunk!`) lives here and is
shared by every `ChunkRepo` query above that mentions held chunks.

| Method | Contract |
|---|---|
| `create` | A hold on a review item or a range; an unknown camera → `NotFound("camera")`. |
| `get`, `list`, `delete` | Holds people created, newest first; an export's is never found (0 rows → `NotFound`). |
| `hold_export`, `renew_exports`, `release_export` | An export job's lease on its range. A new one also drops leases past their end; renewing a released one revives nothing. |

**`DetectionRepo`** (`repositories/detection.rs:23-35`)

| Method | Contract |
|---|---|
| `insert` | Plain insert; no conflict classification (fresh `EventId`). |
| `acknowledge` | Sets `acknowledged_at`; 0 rows → `NotFound` (`detection.rs:83-89`). |
| `list` | `DetectionFilter { camera_id, label, since (>=), until (<), only_unacknowledged, review_item_id }`, `ORDER BY occurred_at DESC LIMIT ? OFFSET ?` (`detection.rs:99-121`). |
| `count` | Same filter, `COUNT(*)` → u64 (clamped ≥ 0). |
| `delete_plates_without_footage` | Deletes the licence plates read before `before` whose segment is not stored; returns how many (adr/0080). |

**`ReviewRepo`** (`repositories/review.rs`): review items (migrations 0012
and 0025, adr/0038).

| Method | Contract |
|---|---|
| `upsert` | Inserts, or rewrites only the columns analysis owns (`severity`, `ended_at`, the labels with their scores, the zones); a reviewer's marks survive every upsert. |
| `close_open` | Ends every open item, of one camera when given, except `keep`, at its latest detection after its start, else at its start; returns how many closed. |
| `close_unowned` | The same for the items of every camera no server leases. |
| `get` | `Option<ReviewItemRow>`. |
| `list` | `ReviewFilter { camera_id, severity, since (>=), until (<), acknowledged, bookmarked, false_positive }` on `started_at`, `ORDER BY started_at DESC, id DESC LIMIT ? OFFSET ?`. |
| `search` | `ReviewFilter` also takes `labels`, `zones` and `identities` (any of each), `min_score` (of the named labels, or any), and `reviewed` by `viewer`. The items after a `ReviewCursor (started_at, id)`, in `list`'s order, each with the viewer's `reviewed_at` (adr/0069). |
| `summary` | The same filter counted per day and severity, newest day first, at an offset from UTC in minutes. |
| `set_reviewed` | Sets or clears one user's own mark; an unknown user or item → `NotFound`. |
| `set_mark` | Sets (`Some`) or clears (`None`) one of the three marks; 0 rows → `NotFound`. |

**`FaceRepo`** (`repositories/face.rs:16-52`)

| Method | Contract |
|---|---|
| `create_identity` | Duplicate **name** → `Conflict("face_identity")` keyed by name (`face.rs:81`). |
| `rename_identity` | Conflict on name collision *and* `NotFound` on 0 rows; server-side `updated_at` (`face.rs:92-108`). |
| `delete_identity` | Idempotent; cascades enrollments and matches. |
| `get_identity` / `list_identities` | `Option` / `ORDER BY name ASC` (`face.rs:135`). |
| `enroll` | Inserts enrollments, and optionally the identity they belong to, in one transaction. Duplicate name → `Conflict("face_identity")`; an identity that does not exist → `NotFound("face_identity")`. |
| `add_enrollment` | Encodes the embedding via `encode_embedding` ([schema.md](schema.md) codec). |
| `delete_enrollment` | Idempotent; cascades that enrollment's matches. |
| `list_enrollments`, `list_enrollments_for_identity` | `ORDER BY created_at ASC` (`face.rs:173`, `face.rs:187`). |
| `record_match` | Plain insert. |
| `list_matches_for_camera` / `_for_identity` | `ORDER BY occurred_at DESC LIMIT ? OFFSET ?`, returning `FaceMatchWithIdentity` — the match joined to its identity's name. The join, not a per-row lookup: a page of matches would otherwise be a page of extra queries, and it is sound because `face_matches.identity_id` cascades on identity delete, so a match cannot outlive the identity it names. |

**`SystemEventRepo`** (`repositories/system_event.rs:16-24`): `record`
(details serialized to `details_json`; serialization failure →
`InvalidRow`, `system_event.rs:41-51`) and `list(since >=, component =,
limit, offset)` ordered `occurred_at DESC LIMIT ? OFFSET ?`
(`system_event.rs:75-89`).

**`AuditRepo`** (`repositories/audit.rs:16-24`): `record` and `list(since
>=, resource =, limit, offset)` ordered `occurred_at DESC LIMIT ? OFFSET ?`
(`audit.rs:76-91`).
Append-only — no update or delete methods exist by design.

**`CameraLeaseRepo`** (`repositories/camera_lease.rs`, migration 0030,
adr/0075). Every time is the database's own.

| Method | Contract |
|---|---|
| `heartbeat` | Registers the server and renews it and every lease it still holds; a lease that ended is not revived. |
| `acquire`, `claim` | Takes unheld cameras, or one, up to a limit. One statement decides, so of several servers asking at once one gets it. |
| `release`, `leave` | Gives up one camera; all of them and the server's own row. |
| `view` | The servers running, their leader, this one's cameras, who holds the others and how many nobody does. |

`Pool::listen` (`signals.rs`) yields what other servers `NOTIFY`: the
journal, the cameras or the leases changed, or `Resync` after a lost
connection, when anything may have. `None` on SQLite.

**Alerts** (migrations 0014 and 0027, adr/0072, [server/alerts](../server/alerts.md)):

| Repository | Contract |
|---|---|
| `AlertRuleRepo` | `create` (unknown user → `NotFound("user")`), `get`, `list_for_user` and `list_enabled` oldest first, `update`, `delete`. |
| `AlertChannelRepo` | `create`, `get`, `list_for_user` oldest first, `delete` (cascades its deliveries). |
| `ArmingRepo` | `get` answers away with no schedule until the first `set`, which upserts the one row. |
| `AlertNotificationRepo` | `record` inserts a notification and its deliveries in one transaction, `ON CONFLICT DO NOTHING` on `(user_id, review_item_id)` or `(user_id, fault_key)`, and answers whether it was new; `get`; `list_for_user` newest first; `deliveries`; `last_notified(rule, trigger, camera)` for cooldown, `None` meaning any camera; `prune_before`. |
| `AlertOutboxRepo` | `due` (pending, `next_attempt_at <= now`, rules' deliveries before test ones, then earliest due first, with channel and notification); `claim` moves `next_attempt_at` to a lease only if it still holds the value read, so one worker wins; `delivered`; `failed` with a retry time stays pending, without one fails. |

`Repositories` implements the `AlertStore` and `AlertOutbox` ports for
`falcon-alerts`. Its audience is `None` for a missing or disabled account,
every camera for an admin or `all_cameras`, else `cameras_for_user`;
`camera_groups_of` is `CameraGroupRepo::groups_of_camera`, read once per
review item or camera fault when a rule is scoped by group;
`replica_backlogs` is `ReplicationRepo::backlogs`, the oldest live
operation each replica is owed, without backfill.

`DetectionFilter`, `AudioFilter` and `ReviewFilter` also carry `cameras:
Option<Vec<CameraId>>`, the caller's granted cameras (adr/0005), which
the API narrows to a camera group's visible members for a `group_id`
filter (adr/0049): `None` is
every camera, an empty set matches no row.

**Identity** (migration 0013, adr/0005, adr/0039):

| Repo | Contract |
|---|---|
| `UserRepo` | `create` (taken username or linked OIDC subject → `Conflict("user")`), `get`, `get_by_username` (the caller lowercases), `get_by_oidc(issuer, subject)`, `list` (`ORDER BY username`), `update(id, &UserChanges, updated_at)` (only the columns `UserChanges` sets, so a concurrent write to another column survives; returns the written row; 0 rows → `NotFound`), `delete` (cascades grants, sessions and tokens; 0 rows → `NotFound`), `count` (zero means first run), `count_active_admins`, `update_keeping_an_admin` and `delete_keeping_an_admin` (`AdminGuarded::LastAdmin` instead of leaving no active admin, judged on the stored role and state with the changes applied; one statement on SQLite, under a transaction-scoped advisory lock on PostgreSQL). |
| `GrantRepo` | `list_for_user` (`ORDER BY camera_id`) and `replace(user, cameras)`, one transaction; duplicates collapse, an unknown camera → `NotFound("camera")` and nothing changes. `list_groups_for_user` and `replace_groups(user, groups)` do the same for group grants (unknown group → `NotFound("camera_group")`). `cameras_for_user` is what access checks read: the camera grants `UNION` the current members of the granted groups (adr/0049). |
| `CameraGroupRepo` | `create` and `update` write the group and its ordered members in one transaction (taken name → `Conflict("camera_group")`, unknown camera → `NotFound("camera")`, nothing written); `get`; `list` by `position`, then name; `delete` (cascades memberships and group grants; 0 rows → `NotFound`); `next_position`; `groups_of_camera`. |
| `SessionRepo` | `create`, `get_by_token_hash` (expired rows too: the caller judges expiry), `list_for_user` (newest first), `delete` (0 rows → `NotFound`), `delete_for_user`, `delete_expired(now)`. |
| `ApiTokenRepo` | `create`, `get_by_token_hash`, `get`, `list_for_user` (newest first), `delete` (0 rows → `NotFound`). |

### The `Repositories` bundle

`Repositories` (`repositories.rs`) holds one `Arc<dyn …Repo>` per
aggregate, the identity repositories (`users`, `grants`, `sessions`,
`api_tokens`) included. `Repositories::from_pool(pool)` wires every
`Sqlx*` impl over clones of one pool; tests build the same struct from
mocks.

## Decisions

- **D1 — WAL + `synchronous=NORMAL` + 5 s busy timeout** (adr/0036,
  which reverses an earlier `FULL`). WAL lets readers proceed under the
  recorder's steady insert load. Under `NORMAL` a commit does not fsync,
  so a power loss can roll back the commits since the last checkpoint.
  `FULL` protected rows that named already-durable per-segment objects;
  fragment rows now name bytes in the never-fsynced spool, which boot
  chunk recovery reconciles against the index anyway, so a rolled-back
  row or a lost spool tail becomes a shorter sealed chunk, never a row
  naming missing bytes
  ([../operations/backup-restore.md](../operations/backup-restore.md)
  A3). Rejected: keeping `FULL`, an fsync per fragment commit that
  protects nothing recovery does not already reconcile.
- **D2 — Compile-time embedded migrations.** The single binary is the
  deployment unit; a version mismatch between binary and migration files is
  impossible.
- **D3 — No multi-statement transactions anywhere.** Every repository
  method is one statement; there is no `begin()`/transaction surface on
  `Pool`. The one exception is internal: a PostgreSQL journal append takes
  a transaction-scoped advisory lock before its insert, so appends commit in
  `seq` order (adr/0037). Consequence accepted deliberately: cross-plane sequences are
  non-atomic — retention deletes the storage object **then** the row
  (`falcon-stream/src/retention.rs:126-129`), and a crash in between leaves
  a row pointing at a deleted object until the next sweep retries
  ([../stream/retention.md](../stream/retention.md)); the recorder writes
  the object then inserts the row, leaving at worst an orphaned object.
  Both divergences are tolerated by design. Rejected: exposing sqlx
  transactions (invites cross-aggregate coupling and long write locks for
  no correctness gain, since object storage can't join the transaction
  anyway).
- **D4 — `NotFound` from mutations, `Option`/empty from reads, idempotent
  deletes.** Mutating something that doesn't exist is a caller bug worth
  surfacing; asking about something that doesn't exist is a normal answer;
  re-deleting must be safe for retry loops.
- **D5 — Conflict classification only where uniqueness is contractual.**
  `from_sqlx` names the entity and the human-meaningful key (camera id,
  storage key, identity name) so the API layer can map conflicts to user
  errors; event-table inserts skip it because their ids are generated.
- **D6 — Saturate, don't error, on u64↔i64.** A segment larger than
  9.2 EB or sequence beyond i64::MAX is not a real input; clamping keeps
  the hot insert path infallible on range.
- **D7 — `updated_at` is server-side.** Stamped by the repo at execution
  time, so it means "row last touched" and cannot drift with caller clocks.
- **D8 — Unconditional `quick_check` at connect.** Booting on a corrupt
  SQLite file turns every later query into an undiagnosable failure;
  failing at connect with a message that names the backup-restore runbook
  is strictly better. Unconditional because the check is milliseconds at
  this database's size (see Design) and a disable flag would be a knob
  without a justified divergence ([../philosophy.md](../philosophy.md) T4).
  `quick_check` over `integrity_check`: skips index-order verification for
  speed; boot needs "is this file sane", not a full audit.
- **D9 — The WAL checkpoint policy is stated, and shutdown truncates.**
  SQLite auto-checkpoints at 1000 pages and applies no `journal_size_limit`
  unless told otherwise. Both defaults are reasonable; leaving them implicit
  is not. The durability story an operator has to reason about spans
  `synchronous`, the auto-checkpoint threshold, and the WAL's growth bound,
  and two of those three were invisible in the code — so an operator sizing
  an edge host had no way to see, let alone tune, how much the metadata
  plane writes ([../operations/host-setup.md](../operations/host-setup.md)).
  They are now pinned in the table above and configurable.

  `journal_size_limit` is the half that changes behaviour rather than merely
  documenting it: a checkpoint rewinds the WAL but does not shrink the file,
  so without a limit one unusually large burst leaves the `-wal` permanently
  grown at its high-water mark. The limit caps that, at the cost of a
  truncate syscall when the limit bites.

  Graceful shutdown additionally runs `PRAGMA wal_checkpoint(TRUNCATE)`
  (`database.checkpoint_on_shutdown`, default `true`) **after every writer
  has drained**, so the next boot's unconditional `quick_check` (D8) reads
  the main database file alone rather than replaying a WAL. It is
  best-effort: `TRUNCATE` takes the writer lock, and a checkpoint that loses
  that race is logged and counted (`falcon_db_wal_checkpoint_total`,
  [../core/observability.md](../core/observability.md)) but never fails the
  shutdown — every committed transaction is already durable in the WAL by
  D1, so a skipped checkpoint costs a larger WAL on the next boot and
  nothing else.

  Rejected: leaving the pragmas implicit (the status quo — invisible policy
  is untunable policy, and this is exactly the "no knob without a justified
  divergence" bar D8 sets, cleared here because edge hardware is a real
  divergence with a real cost); a periodic background checkpoint task
  (auto-checkpoint already does this work incrementally on the committing
  connection, and a second checkpointer would contend for the writer lock
  against live recording for no gain); and `wal_checkpoint(FULL)`/`RESTART`
  at shutdown (they rewind without truncating, leaving the file at its
  high-water mark — the thing the limit exists to prevent).

## Assumptions

- **A1** — All repos share one `Pool` (cheap clones of one sqlx pool); the
  5 s busy timeout plus WAL absorbs writer contention at the expected write
  rate (~0.5 segment rows/s per camera).
- **A2** — Rows were written by these repositories: UUIDs parse, enum
  strings match, embeddings decode. Violations surface as `InvalidRow`, not
  panics.
- **A3** — `limit`/`offset` are `u32`, bounded by the GraphQL layer; no
  repo defends against pathological pagination values.

## Current deviations

None.
