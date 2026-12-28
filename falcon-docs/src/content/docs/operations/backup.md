---
title: "Backup and off-site copies"
status: draft
---

You need four things to get your footage back:

1. **the master key**, stored apart from everything else;
2. the database, which holds the index and the wrapped data keys;
3. the footage store;
4. the configuration file.

**Without the master key or the database, encrypted footage is lost for good.**

## Off-site with a replica

```toml
[[storage.replicas]]
kind = "s3"
bucket = "falcon-offsite"
region = "us-east-1"
access_key_id = "falcon"
secret_key_env = "OFFSITE_SECRET_KEY"
```

Falcon then copies:

- footage, seconds after it is stored, and everything from before the replica
  existed;
- a **SQLite** database, as a sealed snapshot every hour, keeping 24
  (`[storage.snapshots]`). This needs a master key and room for a copy in
  `storage.spool_dir`.

It does not copy the master key, the configuration file, or a PostgreSQL
database: use `pg_dump` or your provider's backups.

Falcon deletes from a replica what it deletes from the primary. To survive a
break-in too, turn on versioning or object lock in the bucket.

Alert on `falcon_replication_lag_seconds`, or on the
[`replication_lag`](../concepts/alerts.md#faults) fault.

### Check it

Run on a schedule. It is safe beside a running server:

```bash
falcon backup verify          # sizes, and a snapshot that opens
falcon backup verify --read   # also downloads and opens all footage
```

It exits nonzero when a replica lacks footage, or has no recent snapshot that
opens. With `--read`, it also does when a chunk does not open or a restore would
refuse its index.

### Restore from it

1. Install Falcon with the same configuration and master key. **Do not start
   it.**
2. `falcon backup restore`. With several replicas, name one with `--from`.
3. `falcon backup verify`, then start Falcon.

- Footage newer than the last snapshot plays too: each chunk carries its own
  index. **Events, pictures and holds made since are lost.** That footage is
  kept as event footage, so hold again what must outlast it.
- Some of it cannot be added, and stays in the replica. The restore counts it:
  footage from later than the day after the snapshot (UTC), whose data keys are
  gone; chunks stored by a version before chunks had an index; and a camera
  added since. If that camera's footage was not encrypted, add the camera again
  under the id shown, then run `falcon backup restore --footage-only`.
- Footage deleted in the last seconds before the loss may come back, until
  retention deletes it again.
- Footage that retention deleted after the snapshot is reported as missing, so
  steps 2 and 3 often exit nonzero. It is no loss when only the oldest footage of
  a camera is listed.
- With PostgreSQL, restore the database first, then run
  `falcon backup restore --footage-only`. It also adds the footage recorded
  after your database backup. The same command refills a replaced footage disk.

## Your own backup

Back up the database **before** the footage, and **at least once a day**. The
data keys of each day exist only in the database. A backup holds those of its
own day and the next (UTC), and footage from later days cannot be opened with it.

```bash
sqlite3 data/falcon.sqlite "VACUUM INTO '/backup/falcon-$(date -u +%F).sqlite'"
```

Never copy the live `.sqlite` file.

To restore: put back the key, the configuration, the database and the footage,
in that order. Then:

1. `falcon store status`, and `falcon store adopt` for each store it refuses.
   **Read [what adopting deletes](../concepts/storage.md#store-identity)
   first.**
2. Start Falcon.
3. `curl localhost:9464/readyz`: every check must be `ok`.

## Replace the master key

1. `falcon generate-key`, and set the new key where
   `storage.encryption.key_vault` points.
2. Stop every server.
3. `falcon keys rotate --old-key-env OLD_KEY` (or `--old-key-file PATH`).
4. Start Falcon.
5. Keep the old key until `falcon backup verify` passes: older snapshots open
   only with it.

## What a failure costs

| Failure | What happens | Lost |
| --- | --- | --- |
| Falcon crashes | restarted by Docker or Kubernetes | the segment being written of each camera, at most 8 s |
| Power cut | the next start keeps what reached the disk | up to the open chunk, 60 s per camera, and database writes since the last checkpoint |
| Footage store down, or read-only | [fallbacks](../concepts/storage.md#stores), else chunks wait on the spool disk and are stored once it is back | nothing, until the spool disk is full |
| Footage disk full | [eviction](../concepts/recording.md#when-the-disk-fills-up) | the oldest footage |
| Spool disk full | an alert, if a rule asks for it; chunks are stored early to make room | what does not fit |
| Database disk full | recording stops, and **no alert can be saved or sent**: watch this disk from outside. It goes on by itself once there is room | what the cameras send until then |
| Footage disk lost | `falcon store init`, then `falcon backup restore --footage-only` | nothing the replica holds |
| Database corrupt | Falcon refuses to start | what is newer than your backup |
| Server lost | restore from the replica | what had not reached it: the open chunk of each camera, 60 s, and seconds of copying; events and holds newer than the last snapshot |
| Footage altered | it does not open | that footage |
| Server clock wrong or stepped | footage keeps the time the clock showed: a step back gives two stretches for the same time, one forward leaves a hole | nothing |

Crash recovery was measured with 5 forced kills under load, on a fast desktop:
ready again in 0.05 s, with nothing lost but the open segment. **Power cuts
have not been tested.** A drive that reports a write before it is done can
lose more.
