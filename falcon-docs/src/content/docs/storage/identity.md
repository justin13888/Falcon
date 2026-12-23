---
title: "Store identity"
status: draft
---

**Owns:** `falcon-storage/src/identity.rs`, `falcon-storage/src/identity/`, `falcon-server/src/store.rs`, `falcon-server/src/store/`
**Related:** [interface.md](interface.md), [redundancy.md](redundancy.md), [../db/schema.md](../db/schema.md) (migration 0019), [../stream/retention.md](../stream/retention.md), [../operations/backup-restore.md](../operations/backup-restore.md)

## Purpose

Retention, the orphan sweep and chunk recovery delete by comparing the
database with a store. If the store is not the one the database describes,
because a volume is unmounted, a disk was swapped or a backup restored,
they delete the wrong things. Store identity (adr/0061) detects that first
and refuses to write or delete.

## Design

### Marker and record

| Side | Holds |
|---|---|
| Marker, `_falcon/store.json` and `_falcon/store.copy.json` in each filesystem root or S3 prefix | store id, database id, last completed open, pending open |
| Database, `database_identity` and `stores` | database id; per store its id, location, last completed open |

An **open** is a sequence number and a unique id. Opening a store writes it
to the marker as pending, records it in the database, then writes it to the
marker as completed, so stopping at any point leaves the two in agreement.
Processes sharing a database take turns through a claim on the `stores` row.
The server opens each store when it starts and every hour after that.

The marker is written to its two keys in turn and read from whichever is
whole, so a write cut short is not a mismatch. Memory backends have no
marker.

### Verdicts

| Found | Verdict |
|---|---|
| Both sides agree | verified |
| No marker, never opened, and no footage, or a chunk or a recording's init segment the database knows | begun as this database's store |
| No marker where a store was open | refused: unmounted, wiped or replaced |
| Another database's id | refused: another installation's store |
| Another store's id than the location's | refused: swapped |
| At a location the database does not know, the id of a store recorded at one still configured | refused: a copy |
| A store id the database lacks, or a later open than the database's | refused: the database was restored from a backup |
| An earlier open than the database's | refused: the store was restored from a backup |
| Equal sequences, different ids | refused: two copies of the database |

A store found at a location the database does not know is followed there
if its recorded location is no longer configured: the store moved. If that
location is still configured, this one is a copy, such as a replica seeded
by copying the primary. Run `falcon store adopt` on the copy once; it gets
an id of its own.

### Effect of a refusal

- `GuardedStorage` fails every `put` and `delete` to that store with
  `StorageError::StoreRefused`; reads pass. A
  [redundant](redundancy.md) write goes on to the next fallback.
- `/readyz` fails its `stores` check with the cause, the
  `storage:identity` health component degrades, and
  `falcon_storage_identity_refused` is 1.
- Retention, eviction and the orphan sweep stop while the **primary** is
  refused. Chunk recovery stops while the primary or a **fallback** is.
- The server keeps running, and chunks already open wait in the spool.
- **Without a fallback, footage is lost while the primary is refused.** A
  new recording writes its init segment to the store first, so it fails
  before any chunk is spooled, and is retried until the store is settled.

Stores are checked at startup, every minute, and before each deleting pass.
A store that does not answer is not a mismatch: it keeps its last verdict
for writes, but no deleting pass runs until it answers.

### Settling a refusal

| Command | Use |
|---|---|
| `falcon store status` | show each store and why it is refused; changes nothing |
| `falcon store adopt [STORE]` | make the store this database's, keeping its footage |
| `falcon store init [STORE]` | begin an empty store in place of a lost one; refuses one with footage |

`STORE` is the name `status` prints, such as `fs:/data/segments`. A running
server picks the change up within a minute. If the cause is an unmounted
volume, mount it instead: the refusal lifts by itself.

After `adopt`, the orphan sweep deletes footage the database does not list
once it is older than `storage.orphan_grace`. Set
`storage.orphan_sweep_enabled = false` first to keep it.

## Assumptions

- **A1** — A database restored from a backup under an hour old, with no
  open since, passes: the marker holds nothing newer.
- **A2** — A volume unmounted under a running server can take writes for up
  to a minute.
- **A3** — The clocks of processes sharing a database agree to within the
  two minutes a claim lasts.

## Current deviations

None.
