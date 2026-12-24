---
title: "Backup, restore, and the failure model"
status: draft
---

**Owns:** operator guidance for backup/restore and the system failure model, `falcon-server/src/backup.rs`
**Related:** [../architecture.md](../architecture.md) (two-plane persistence, D5 fail-fast), [../db/repositories.md](../db/repositories.md) (WAL, boot `quick_check` D8), [../storage/encryption.md](../storage/encryption.md) (master key, AAD binding), [../storage/redundancy.md](../storage/redundancy.md), [../storage/interface.md](../storage/interface.md) (layout v1, disk monitor), [../stream/retention.md](../stream/retention.md), [../api/http.md](../api/http.md) (readiness D5)

## Purpose

What an operator must copy to survive losing the host, in what order to
put it back, and — the other half of the same question — which failures
Falcon handles by itself versus which belong to the platform under it.

## Design

### Off-site backup with a replica

Configure a replica and Falcon keeps footage and database off the box by
itself (adr/0010, adr/0063):

```toml
[[storage.replicas]]
kind = "s3"
bucket = "falcon-offsite"
region = "us-east-1"
access_key_id = "falcon"
secret_key_env = "OFFSITE_SECRET_KEY"
```

- **Footage** is copied seconds after it is stored, retried until the
  replica has it, and backfilled when the replica is new
  ([../storage/redundancy.md](../storage/redundancy.md)).
- **The database**, when it is SQLite, is snapshotted every hour and the last
  24 snapshots are kept (`[storage.snapshots]`,
  [../configuration.md](../configuration.md)). Each is sealed under the
  master key, whether or not footage is encrypted, so one must be
  configured. Taking one needs free space in `storage.spool_dir` for a copy
  of the database.
- **PostgreSQL is not snapshotted.** Use its own tools, such as `pg_dump` or
  a managed service's backups.
- **You** keep the master key and the config TOML somewhere else. Falcon
  copies neither.

Choose the interval by the footage you can afford to lose from the index: a
restored database does not list what was recorded after its snapshot, and
that footage does not play, though the replica holds it. The interval can go
down to `1m`; every snapshot writes the whole database to the primary and to
each replica.

Falcon deletes from a replica what retention deletes from the primary. To
survive a compromised server too, turn on versioning or object lock in the
bucket.

After `falcon keys rotate`, older snapshots open only with the old key. The
server takes a new one when it starts; keep the old key until
`falcon backup verify` passes.

#### Check it

`falcon backup verify` compares each replica with the database and exits
nonzero when one:

- lacks a chunk, or holds it at another size;
- has no snapshot that opens;
- has a newest snapshot more than two `storage.snapshots.interval`s and
  15 minutes older than the newest footage. Snapshots have stopped, or are
  not reaching the replica. A server that is off, or was just restored,
  passes however old its snapshot is, as it records nothing newer;
- has a newest snapshot dated ahead of the clock. A restore would take it
  first, so name another with `--snapshot` until the clock has passed it.

Still frames are copied and restored like footage, but one that is missing
is not reported.

Chunks still queued are counted, not failed. It is safe beside a running
server; run it on a schedule. `--read` also reads every fragment back and
opens it, which downloads all the footage.

#### Rebuild a lost server from it

1. Install Falcon with the same config TOML and `FALCON_MASTER_KEY`. Do not
   start it.
2. Run `falcon backup restore`. It writes the database from the newest
   snapshot, takes the replica back as this database's, begins the empty
   primary and copies the footage to it. With several replicas, name one
   with `--from`; `--snapshot NAME` picks an older snapshot.
3. Run `falcon backup verify`, then start Falcon.

**Expired footage is listed as missing.** The snapshot still lists what
retention deleted after it was taken, from the primary and the replica alike,
and neither command can tell that from a loss. On a server whose retention
is running, expect steps 2 and 3 to exit nonzero over it. It is no loss when
the missing chunks are ones retention would have deleted by the time the
server was lost: normally the oldest of their camera, or footage a
motion-only camera does not keep. Start Falcon then; its retention drops
them from the database as they expire. Recent footage missing beside them is
a real loss.

It never replaces a database that exists, and running it again copies only
what is still missing. With PostgreSQL, restore the database first, then run
`falcon backup restore --footage-only`. The same command refills a replaced
primary disk while the database is intact.

The rest of this page covers backups you make yourself.

### What to back up

Four things, in order of pain-if-lost:

1. **`FALCON_MASTER_KEY`** (or the key file, for the `file` vault). With
   encryption enabled, **losing the master key loses all encrypted
   footage** — there is no recovery path. It wraps the data keys in the
   database's `data_keys` table, so **losing the database loses the
   footage too** ([../storage/encryption.md](../storage/encryption.md));
   replace the key only through `falcon keys rotate`. Store the key in a
   secret manager or offline,
   never alongside the backups it protects.
2. **The SQLite database** — **at least once per UTC day** when
   encryption is on (see *The data-key window* below). Without a replica,
   the one supported online method is:

   ```sql
   VACUUM INTO '/backup/falcon-YYYY-MM-DD.sqlite';
   ```

   (e.g. `sqlite3 data/falcon.sqlite "VACUUM INTO '…'"`). It is plain SQL —
   any client can drive it, it is WAL-safe with the server running, and it
   produces a compact single-file snapshot. Do **not** copy the raw
   `*.sqlite` file of a live server; a mid-write copy is exactly the
   corruption the boot `quick_check`
   ([../db/repositories.md](../db/repositories.md) D8) will then refuse.
3. **The segment object store** — the filesystem root(s) (default
   `data/segments`) or the S3 bucket. Bytes are sealed at rest when
   encryption is on, so the backup medium needs no additional trust.
4. **The config TOML** (and any env files feeding `FALCON_*` variables).

### The data-key window

Each camera's footage of a UTC day is sealed under that camera's data key
for the day, and that key exists only in the database
([../storage/encryption.md](../storage/encryption.md)). Falcon makes each
key ahead: at boot, and then hourly, a provisioning pass stores the keys
of today, tomorrow and the day after for every camera, and a camera's
first seal of a day stores that day's and the next day's. Passes are not
aligned to midnight, so the last pass before a snapshot taken during day
D ran on D or late on D−1, and either way stored the keys of D and D+1.
So a snapshot of a running server taken during day D holds every key for
D and D+1, for every camera that existed at the last pass before it
(passes start hourly).

Restoring that snapshot opens all footage sealed through the end of
D+1. Footage sealed **on D+2 or later** — on this host or in its
replicas — needs a key the snapshot lacks and is lost for good. So is
the footage of a camera added less than an hour before the snapshot
(after the last pass before it) that it sealed after the snapshot on a
day whose key none of its seals before the snapshot made: such a camera
holds only the keys its own seals made, each seal day's and the next. If
it sealed on D before the snapshot, it loses nothing through D+1; if it
had not sealed yet, it loses its D and D+1 footage. A pass that fails is logged as
a warning and retried an hour later; until one succeeds, the window is
the last successful pass's. Hence the daily backup: with one each day, a
restore loses no footage the object backup holds, beyond those
exceptions. Keys are never deleted, so a newer snapshot opens everything
an older one did.

### Restore order

For a backup of your own; `falcon backup restore` does steps 3 to 5 from a
replica.

Key → config → database → objects → adopt → start → verify:

1. Provision `FALCON_MASTER_KEY` / the key file.
2. Put the config TOML in place.
3. Copy the database snapshot to `database.url`'s path.
4. Restore the object store root/bucket.
5. Run `falcon store status`. A store that no longer matches the restored
   database is refused: nothing is recorded to it or deleted from it
   ([../storage/identity.md](../storage/identity.md)). Run
   `falcon store adopt STORE` for each, or `falcon store init STORE` for
   one replaced by an empty disk. Read *Consistency after a partial
   restore* first: adopting lets the orphan sweep delete footage newer
   than the snapshot.
6. Start Falcon. Boot runs migrations and `quick_check`; a corrupt
   snapshot fails here, loudly.
7. `curl :9464/readyz` — the `cameras`, `database`, `storage` and `stores`
   checks must all be `ok`.

### Consistency after a partial restore

The two planes are intentionally not transactionally coupled
([../architecture.md](../architecture.md)): a DB snapshot and an object
backup taken at different moments diverge. Falcon refuses a store that
does not match the database until an operator adopts it (adr/0061); a
snapshot taken under an hour before the failure can pass unnoticed. After
that, both directions are tolerated:

- **Row without bytes** (object backup older): playback of that segment
  404s; the retention sweeper eventually deletes the row (its
  storage-delete is idempotent,
  [../stream/retention.md](../stream/retention.md)).
- **Bytes without row** (DB snapshot older): footage recorded after the
  snapshot is invisible to the API, and the orphan sweeper deletes it once
  it is older than `storage.orphan_grace` (default 1 h). To keep the files,
  set `storage.orphan_sweep_enabled = false` before adopting the store.

Back up the database *before* the object store if the two runs are
sequential — a row-without-bytes heals automatically, and the sweeper
never resurrects deleted footage.

### Failure model — who handles what

| Failure | Handled by | How |
|---|---|---|
| Process crash / panic | **Falcon + orchestrator** | `panic = "unwind"` (release profile); a panicking or failing task is restarted alone with jittered backoff and the process keeps running (adr/0054); a process that dies outright is restarted by the orchestrator (`restart: unless-stopped`); boot is crash-safe (migrations + `quick_check`) |
| Camera flaps | **Falcon** | supervisor reconnect loop with exponential backoff ([../stream/supervision.md](../stream/supervision.md)) |
| Primary storage backend failure | **Falcon** | synchronous fallbacks within the `fallback_budget` ([../storage/redundancy.md](../storage/redundancy.md)) |
| Replica unreachable | **Falcon** | what it is owed waits in the database and is retried; `falcon_replication_lag_seconds` rises and `storage:replication` degrades ([../storage/redundancy.md](../storage/redundancy.md)) |
| Server burned or stolen | **Falcon (copies) + operator (restore)** | `falcon backup restore` from a replica; footage newer than the last snapshot is not indexed |
| Store unmounted, swapped, wiped or restored apart from the database | **Falcon (detect) + operator (settle)** | the store is refused: no writes, no deletes, `/readyz` fails `stores` with the cause; remount it, or run `falcon store adopt` or `init` ([../storage/identity.md](../storage/identity.md)) |
| Disk filling up | **Falcon (signal) + operator (action)** | disk gauges and below-watermark eviction ([../storage/interface.md](../storage/interface.md)); the gauges are the alert channel, `/readyz` never checks disk (adr/0076), recording continues best-effort; freeing space / retention tuning is the operator's move |
| Filesystem remounted read-only / ENOSPC on write | **Falcon (signal)** | classified as `MediaCondition` → `falcon_storage_media_condition_total` + warn; writes fail over to fallbacks if configured, else the camera chain retries with backoff |
| SQLite file corruption | **Falcon (detect) + operator (restore)** | boot `quick_check` refuses to start and names this runbook; restore the DB snapshot — segment bytes are unaffected |
| Corrupted/tampered segment bytes | **Falcon (detect)** | with encryption on, every read is Poly1305-authenticated — corrupt bytes fail loudly (`OpenFailed`), never play garbage ([../storage/encryption.md](../storage/encryption.md)) |
| Disk/hardware redundancy | **Admin** | RAID/ZFS/battery-backed storage; Falcon's fallbacks/replicas complement, not replace, device redundancy |
| Memory corruption | **Admin (ECC) + Falcon (containment)** | ECC RAM is the real defense; Falcon's containment is per-task restart + authenticated reads + boot `quick_check` — a task's corrupt in-memory state dies with the task instead of persisting |
| Power loss | **Falcon (bounded window) + admin (hardware)** | a sealed chunk is fsynced on upload; the open chunk lives in the never-fsynced spool and SQLite runs `synchronous=NORMAL` (adr/0036) — a power loss can lose the open chunk's tail and the commits since the last checkpoint, and boot chunk recovery keeps the fragments whose bytes survived whole and seals them; an uploaded object whose row was rolled back is reconciled by the orphan sweeper ([../stream/retention.md](../stream/retention.md)). Admin still owns UPS and honest drive write caches — an fsync a disk lies about is below every software layer |
| TLS, network policy | **Admin** | reverse proxy + firewall ([reverse-proxy.md](reverse-proxy.md)) |

### Reliability targets

The failure model above says *who* handles each failure; these are the
numbers that say *how well*. They are design targets with a stated
measurement method, not an SLA, and every one of them is scoped narrowly
on purpose. The two crash targets are measured by
`falcon-bench --scenario crash-recovery` ([benchmarks.md](benchmarks.md));
the committed baseline is
`falcon-bench/baselines/2026-08-15-ryzen-7800x3d.md`.

| Target | Value | Measured (baseline above: 5 × SIGKILL under load, 4 cams @ 30 fps, NVMe) |
|---|---|---|
| Crash-to-ready | **≤ 30 s** from process exit to `/readyz` 200 | max **0.052 s**, mean 0.052 s over 5 post-kill restarts; `quick_check` ok 5/5 |
| Bounded footage loss per crash | **at most the one in-flight segment per camera** — ≤ `max_segment_duration` = **8 s** ([../stream/recording.md](../stream/recording.md)) | rows-without-bytes and bytes-without-rows both **0** in every iteration (bound: ≤ 1 per camera); the in-flight segment buffer dies whole — bytes and row together — so the loss is exactly the unsealed tail |
| Recording availability | **≥ 99.9 %** of wall-clock time per camera per 30-day window, excluding planned restarts and camera-side outages | the gap query below; no 30-day production window has been recorded against it yet |

The measured column is evidence about **process crash only** (SIGKILL —
the kernel still flushes every completed write). Power-loss durability
rests on boot chunk recovery under `synchronous=NORMAL` (adr/0036), not
on measurement — the residual fault-injection confirmation is
[benchmarks.md](benchmarks.md) V2 — and neither number above may be
quoted as a power-loss guarantee.

#### Measuring recording availability

A **gap** is any interval > 2 × `max_segment_duration` (16 s at the
default 8 s) between one segment's end
(`started_at + duration_seconds`) and the next segment's start for the
same camera. Availability over a window = 1 − (summed gap seconds ÷
window seconds), per camera, after subtracting intervals where the
camera was disabled or camera-side-unreachable (its `system_events`
state-change rows) and planned restarts. Offline, against the live
database or any `VACUUM INTO` snapshot:

```sql
WITH seg AS (
  SELECT camera_id,
         julianday(started_at) * 86400.0                    AS start_s,
         duration_seconds
  FROM segments
  WHERE started_at >= datetime('now', '-30 days')
), gaps AS (
  SELECT camera_id,
         start_s - LAG(start_s + duration_seconds)
           OVER (PARTITION BY camera_id ORDER BY start_s)   AS gap
  FROM seg
)
SELECT camera_id,
       SUM(CASE WHEN gap > 16.0 THEN gap ELSE 0 END)        AS gap_seconds,
       1.0 - SUM(CASE WHEN gap > 16.0 THEN gap ELSE 0 END)
             / (30.0 * 86400.0)                             AS availability
FROM gaps GROUP BY camera_id;
```

The window must not exceed the camera's `recording.continuous_days` (default 7) —
the retention sweeper deletes older rows, and a swept row is not a gap.
With retention shorter than 30 days, run the query per retention window
and accumulate. Live, the same signal is
`falcon_recorder_segments_total{camera=…}` going flat for more than
2 × `max_segment_duration` while the camera is healthy — usable as an
alert rule on any Prometheus setup scraping `/metrics`.

What crash-to-ready **does** cover: process exit (abort, SIGKILL,
OOM kill, host reboot) through orchestrator restart, migrations, boot
`PRAGMA quick_check` ([../db/repositories.md](../db/repositories.md) D8),
storage probe, and camera supervisor start. What it **does not** cover:
OIDC discovery against a down IdP (eager at boot, unbounded by a remote
party), first-boot model loading for CV, and restore from backup — a
restore is a human procedure, not a recovery-time target.

What the 8 s loss bound **does** cover: frames buffered in the recorder's
`SegmentBuffer` that had not yet been flushed into a fragment, on a
**process crash** — a fragment appended to the spool survives it in the
page cache, and boot chunk recovery seals it. Under **power loss** the
bound widens to the open chunk (adr/0036): the spool is never fsynced and
SQLite runs `synchronous=NORMAL` (A3), so a camera can lose up to
`storage.chunk_duration` (60 s by default) of footage that had not been
sealed. A sealed chunk is fsynced on upload (`storage.fsync_on_write`,
A1) and survives. The bound does **not** cover a disk whose write cache
acknowledges flushes it has not performed — battery-backed or
honest-flush storage is the admin's half of the failure model above.

The three targets compose to a single operator-facing statement: an
unplanned crash costs less than ten seconds of footage per camera and the
recorder is capturing again inside half a minute.

## Decisions

- **D1 — `VACUUM INTO` is the one SQLite backup method**, for Falcon's own
  snapshots and for yours.
  Plain SQL (works from any client, no `sqlite3` CLI dependency in the
  image), WAL-safe online, and the output is a compact, integrity-checked
  single file. Rejected: documenting `.backup` as an alternative (a second
  method to test for zero capability gain) and raw file copies (unsafe on
  a live WAL database).
- **D2 — SQLite snapshots go off-site on a built-in schedule** (adr/0010,
  adr/0063, reversing the earlier "no built-in scheduler"): a replica
  without the database that indexes it and holds its keys restores nothing.
- **D3 — The backup boundary.** Falcon copies footage and its SQLite
  database off the box. The master key, the config and PostgreSQL are the
  operator's. **Filesystem snapshots and volume backups belong to the
  operating system**: a copy on the same host shares the failure domain it
  is meant to survive. Rejected: shelling out to `lvcreate`/`zfs snapshot`
  (privilege escalation for the container and per-platform branching).

## Assumptions

- **A1 — A sealed chunk is fsynced; the open chunk and the WAL tail are
  not.** Filesystem writes fsync file + parent directory on close
  (`storage.fsync_on_write`, default `true`,
  [../storage/backends.md](../storage/backends.md)), once per sealed
  chunk; opting out (`false`) restores the page-cache window for
  flash-wear-sensitive installs. The open chunk lives in the never-fsynced
  spool and SQLite runs `synchronous = NORMAL` in WAL
  ([../db/repositories.md](../db/repositories.md) D1), so the open chunk
  and the commits since the last checkpoint are the power-loss window,
  which boot chunk recovery reconciles (A3). This resolves the
  configurable-fsync ask tracked as
  [#5](https://github.com/justin13888/Falcon/issues/5).
- **A2** — Backups are taken from the deployment's persistent volume
  ([deployment.md](deployment.md) A1); the memory storage backend is
  dev-only and has nothing to back up.
- **A3 — Power-loss loss is bounded by boot chunk recovery, not by
  `synchronous=FULL`** (adr/0036, which reverses the earlier `FULL`
  choice). Under `NORMAL`, SQLite does not fsync the WAL at every commit,
  so a power loss can roll back commits since the last checkpoint, and
  the spool can lose its unsynced tail. Neither leaves a row naming
  missing bytes: at boot, before any camera starts, every chunk still
  `open` is reconciled — the fragments wholly inside the bytes that
  survived are kept, the index rows past them deleted, and the rest
  sealed ([../stream/recording.md](../stream/recording.md)). A sealed
  chunk whose `sealed` mark was rolled back is re-marked from its stored
  object; an uploaded object whose row was rolled back entirely is
  reconciled by the orphan sweeper
  ([../stream/retention.md](../stream/retention.md)). The window is, per
  camera, at most the open chunk. This holds by design, not by
  measurement (no fault-injection rig has demonstrated it end to end,
  [benchmarks.md](benchmarks.md) V2); it assumes fsync reaches stable
  media — a drive cache that lies about flushes is the admin's problem
  in the failure model above, below every software layer.

- **A4 — Database backups run at least daily when encryption is on.**
  Data keys are made one UTC day ahead, so a snapshot opens footage
  sealed through the end of the day after it was taken, and no later
  (*The data-key window*). The built-in snapshots are hourly by default.

## Current deviations

None.
