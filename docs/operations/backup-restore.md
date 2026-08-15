# Backup, restore, and the failure model

**Owns:** operator guidance for backup/restore and the system failure model (no source files)
**Related:** [../architecture.md](../architecture.md) (two-plane persistence, D5 fail-fast), [../db/repositories.md](../db/repositories.md) (WAL, boot `quick_check` D8), [../storage/encryption.md](../storage/encryption.md) (master key, AAD binding), [../storage/redundancy.md](../storage/redundancy.md), [../storage/interface.md](../storage/interface.md) (layout v1, disk monitor), [../stream/retention.md](../stream/retention.md), [../api/http.md](../api/http.md) (readiness D5)

## Purpose

What an operator must copy to survive losing the host, in what order to
put it back, and — the other half of the same question — which failures
Falcon handles by itself versus which belong to the platform under it.

## Design

### What to back up

Four things, in order of pain-if-lost:

1. **`FALCON_MASTER_KEY`** (or the key file, for the `file` vault). With
   encryption enabled, **losing the master key loses all encrypted
   footage** — there is no recovery path, and because the AAD is the
   storage key ([../storage/encryption.md](../storage/encryption.md) D3),
   sealed objects cannot even be re-homed under a different key without
   decrypt-and-re-encrypt. Store the key in a secret manager or offline,
   never alongside the backups it protects.
2. **The SQLite database.** The one supported online method is:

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

### Restore order

Key → config → database → objects → start → verify:

1. Provision `FALCON_MASTER_KEY` / the key file.
2. Put the config TOML in place.
3. Copy the database snapshot to `database.url`'s path.
4. Restore the object store root/bucket.
5. Start Falcon. Boot runs migrations and `quick_check`; a corrupt
   snapshot fails here, loudly.
6. `curl /health/ready` — `database`, `storage` (and `disk`) checks must
   all be `ok`.

### Consistency after a partial restore

The two planes are intentionally not transactionally coupled
([../architecture.md](../architecture.md)): a DB snapshot and an object
backup taken at different moments diverge slightly, and both directions
are tolerated by design:

- **Row without bytes** (object backup older): playback of that segment
  404s; the retention sweeper eventually deletes the row (its
  storage-delete is idempotent,
  [../stream/retention.md](../stream/retention.md)).
- **Bytes without row** (DB snapshot older): orphaned objects are
  invisible to the API and harmless; they age out only with the recording
  prefix, which is the accepted system-wide orphan policy.

Back up the database *before* the object store if the two runs are
sequential — a row-without-bytes heals automatically, and the sweeper
never resurrects deleted footage.

### Failure model — who handles what

| Failure | Handled by | How |
|---|---|---|
| Process crash / panic | **Falcon + orchestrator** | `panic = "abort"` (release profile); any supervised task death trips whole-process shutdown ([../architecture.md](../architecture.md) D5); the orchestrator restarts (`restart: unless-stopped`); boot is crash-safe (migrations + `quick_check`) |
| Camera flaps | **Falcon** | supervisor reconnect loop with exponential backoff ([../stream/supervision.md](../stream/supervision.md)) |
| Primary storage backend failure | **Falcon** | synchronous fallbacks within the `fallback_budget`, async replicas ([../storage/redundancy.md](../storage/redundancy.md)) |
| Disk filling up | **Falcon (signal) + operator (action)** | disk gauges + readiness `disk` watermark ([../storage/interface.md](../storage/interface.md)); readiness is the alert channel, recording continues best-effort ([../api/http.md](../api/http.md) D5); freeing space / retention tuning is the operator's move |
| Filesystem remounted read-only / ENOSPC on write | **Falcon (signal)** | classified as `MediaCondition` → `falcon_storage_media_condition_total` + warn; writes fail over to fallbacks if configured, else the camera chain retries with backoff |
| SQLite file corruption | **Falcon (detect) + operator (restore)** | boot `quick_check` refuses to start and names this runbook; restore the DB snapshot — segment bytes are unaffected |
| Corrupted/tampered segment bytes | **Falcon (detect)** | with encryption on, every read is Poly1305-authenticated — corrupt bytes fail loudly (`OpenFailed`), never play garbage ([../storage/encryption.md](../storage/encryption.md)) |
| Disk/hardware redundancy | **Admin** | RAID/ZFS/battery-backed storage; Falcon's fallbacks/replicas complement, not replace, device redundancy |
| Memory corruption | **Admin (ECC) + Falcon (containment)** | ECC RAM is the real defense; Falcon's containment is `panic = "abort"` + fail-fast restart + authenticated reads + boot `quick_check` — corrupt state dies with the process instead of persisting |
| Power loss | **Admin + accepted window** | see A1 below |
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
| Crash-to-ready | **≤ 30 s** from process exit to `/health/ready` 200 | max **0.052 s**, mean 0.052 s over 5 post-kill restarts; `quick_check` ok 5/5 |
| Bounded footage loss per crash | **at most the one in-flight segment per camera** — ≤ `max_segment_duration` = **8 s** ([../stream/recording.md](../stream/recording.md)) | rows-without-bytes and bytes-without-rows both **0** in every iteration (bound: ≤ 1 per camera); the in-flight segment buffer dies whole — bytes and row together — so the loss is exactly the unsealed tail |
| Recording availability | **≥ 99.9 %** of wall-clock time per camera per 30-day window, excluding planned restarts and camera-side outages | the gap query below; no 30-day production window has been recorded against it yet |

The measured column is evidence about **process crash only** (SIGKILL —
the kernel still flushes every completed write). Power-loss durability of
the metadata plane remains unverified: A3/V3 stand, and neither number
above may be quoted as a power-loss guarantee.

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

The window must not exceed the camera's `retention_days` (default 7) —
the retention sweeper deletes older rows, and a swept row is not a gap.
With retention shorter than 30 days, run the query per retention window
and accumulate. Live, the same signal is
`falcon_recorder_segments_total{camera=…}` going flat for more than
2 × `max_segment_duration` while the camera is healthy — usable as an
alert rule on any Prometheus setup scraping `/metrics`.

What crash-to-ready **does** cover: process exit (panic/abort, SIGKILL,
OOM kill, host reboot) through orchestrator restart, migrations, boot
`PRAGMA quick_check` ([../db/repositories.md](../db/repositories.md) D8),
storage probe, and camera supervisor start. What it **does not** cover:
OIDC discovery against a down IdP (eager at boot, unbounded by a remote
party), first-boot model loading for CV, and restore from backup — a
restore is a human procedure, not a recovery-time target.

What the 8 s loss bound **does** cover: frames buffered in the recorder's
`SegmentBuffer` that had not yet been flushed and sealed. Once a segment
is written it is fsynced by default (`storage.fsync_on_write`, A1). What
it **does not** cover: the SQLite side of the same window — see A3, which
is currently an open question, not a guarantee.

The three targets compose to a single operator-facing statement: an
unplanned crash costs less than ten seconds of footage per camera and the
recorder is capturing again inside half a minute.

## Decisions

- **D1 — `VACUUM INTO` is the one documented database backup method.**
  Plain SQL (works from any client, no `sqlite3` CLI dependency in the
  image), WAL-safe online, and the output is a compact, integrity-checked
  single file. Rejected: documenting `.backup` as an alternative (a second
  method to test for zero capability gain) and raw file copies (unsafe on
  a live WAL database).
- **D2 — No built-in backup scheduler.** Scheduling, rotation, and
  off-site shipping are jobs cron/systemd-timers/restic already do well;
  Falcon ships the safe primitive and this runbook
  ([../philosophy.md](../philosophy.md) T1). Rejected: an internal backup
  task with its own retention logic. D3 now states *why* this is a
  boundary rather than a missing feature.
- **D3 — The backup boundary, in three parts.** Falcon owns exactly one
  of them.
  1. **Off-site footage is encrypted asynchronous S3 replicas.** Segment
     bytes are already sealed at rest ([../storage/encryption.md](../storage/encryption.md)),
     and the replica path ([../storage/redundancy.md](../storage/redundancy.md))
     ships them off the box without blocking the recording hot path. This
     is Falcon's footage-durability story and it is in-tree.
  2. **SQLite and config backup is an operator runbook** — `VACUUM INTO`
     (D1) plus whatever cron/systemd-timer/restic the site already runs.
     These are small, infrequently-changing, and already well served.
  3. **Filesystem snapshots and volume backups belong to the operating
     system, not to this application.** LVM/ZFS snapshots, storage-array
     snapshots, and hypervisor volume backups are OS and platform
     features, and Falcon deliberately does not reimplement, schedule, or
     orchestrate them.

  The rationale for (3) is the rationale for D2 stated properly: **an
  application that backs itself up is trusting the same process, the same
  disk, and the same failure domain it is meant to survive.** A backup
  task inside the server dies with the panic it was supposed to insure
  against, writes through the filesystem that just went read-only, and
  competes for the I/O budget of the recorder it is protecting. Backup
  must live outside the blast radius of the thing being backed up, and the
  layer that satisfies that is the OS. Rejected: a snapshot integration
  that shells out to `lvcreate`/`zfs snapshot` (privilege escalation for
  the container, per-platform branching, and Falcon impersonating a backup
  product it has no business being).

## Assumptions

- **A1 — Segment fsync is on by default; the SQLite tail window remains.**
  Filesystem segment writes fsync file + parent directory on close
  (`storage.fsync_on_write`, default `true`,
  [../storage/backends.md](../storage/backends.md)), so a completed
  segment survives power loss; opting out (`false`) restores the
  page-cache window for flash-wear-sensitive installs. SQLite
  (`synchronous = NORMAL` in WAL,
  [../db/repositories.md](../db/repositories.md) D1) can still lose the
  tail of the WAL — rows recover *consistent*, possibly missing the final
  seconds. This resolves the configurable-fsync ask tracked as
  [#5](https://github.com/justin13888/Falcon/issues/5).
- **A2** — Backups are taken from the deployment's persistent volume
  ([deployment.md](deployment.md) A1); the memory storage backend is
  dev-only and has nothing to back up.
- **A3 — `synchronous=NORMAL` is not yet reconciled with the loss bound;
  this is an open item, not a guarantee.** The pool sets
  `synchronous = NORMAL` in WAL mode
  ([../db/repositories.md](../db/repositories.md) D1). Under that pragma
  SQLite does **not** fsync the WAL on every commit; it syncs at
  checkpoints. The consequence is precise and must not be glossed: a
  *process* crash loses nothing committed (the WAL is in the page cache
  and the OS still owns it), but a **power loss or host-level hard reset
  can lose the tail of the WAL — recently committed transactions that the
  application was told had succeeded.** The reliability table above
  promises footage loss bounded by one segment; that promise is currently
  checked only against process crash. Against power loss it is
  **unverified**, because a segment whose bytes were fsynced to disk can
  still lose its `segments` row, producing bytes-without-row (invisible
  footage) rather than the symmetric case. Two acceptable resolutions,
  both open:
  1. **Measure it** — fault-injection or VM-level forced reset showing the
     actual loss window under NORMAL on the target filesystem, and restate
     the bound to whatever that measurement supports.
  2. **Move the segment-row write path to `synchronous = FULL`**, paying
     an fsync per segment commit (one per camera per ≤ 8 s — plausibly
     affordable, and measurable via `falcon-bench`) and keeping NORMAL for
     everything else.

  Until one of those lands, the honest statement is: the 8 s bound holds
  for process crashes, and power-loss durability of the metadata plane is
  not established. Do not cite the bound as a power-loss guarantee. This
  supersedes the softer framing in A1, which describes the same window as
  merely "possibly missing the final seconds".

## Current deviations

- **V3 — `synchronous=NORMAL` vs. the loss bound is unresolved (A3).**
  Neither the measurement nor the `synchronous = FULL` segment-row write
  path exists. This is the one deviation on this page that can turn a
  documented guarantee into a false one, and it should be closed before
  the loss bound is quoted anywhere operator-facing.
