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
  task with its own retention logic.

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

## Current deviations

None.
