---
title: "Storage and encryption"
status: draft
---

## Stores

| Role | Key | |
| --- | --- | --- |
| Primary | `storage.primary` | a filesystem or an S3 bucket |
| Fallbacks | `storage.fallbacks` | tried in order when the primary fails, all within `storage.fallback_budget` (10 s) |
| Replicas | `storage.replicas` | off-site copies, sent in the background and never delaying recording |

Each replica is owed a copy of everything stored and a delete of everything
deleted. What it is owed waits in the database and is retried until it is
done. A new replica is sent everything recorded before.

Each chunk ends with its own index, sealed like the footage. A database
restored from a backup takes in the chunks recorded since from it
([how](../operations/backup.md#restore-from-it)).

With the primary in a bucket, the provider's own replication also works. Then
back up the database yourself: Falcon takes snapshots of it only with a
replica.

## Encryption

`storage.encryption.enabled` is **off by default**; the example
configuration, compose and the Helm chart turn it on.

```mermaid title="Keys"
flowchart LR
  master[Master key, outside Falcon]:::external -->|wraps| data[Data key per camera and day]:::server
  data --> db[(Database, wrapped)]:::store
  data -->|seals| footage[(Footage)]:::store
```

- Everything is sealed with XChaCha20-Poly1305. Altered or moved footage fails
  to open rather than play.
- **Lose the master key, and the footage is gone.** The same goes for losing the
  database, which holds the wrapped data keys.
- `falcon keys rotate` changes the master key without rewriting footage
  ([how](../operations/backup.md#replace-the-master-key)).

| Sealed | Not sealed |
| --- | --- |
| footage, still frames, and what is written about them (event search, descriptions) | the rest of the database: names, times, detections, plates, enrolled faces, accounts |
| camera passwords, always | the names and sizes of stored objects |
| faces kept to enroll people from, always | the configuration file, logs |
| database snapshots, always | |

Encrypt the disk that holds the database if a stolen drive worries you.

## Store identity

Falcon marks each store as belonging to its database. If the two stop matching
(a volume not mounted, a swapped disk, a backup restored) it refuses to write
to or delete from the store, `/readyz` fails with the cause, and
`falcon store status` explains it.

| Then | Run |
| --- | --- |
| it was the wrong disk | mount the right one |
| you restored a backup | `falcon store adopt` |
| the disk was replaced by an empty one | `falcon store init` |

**Adopting lets Falcon delete footage the database does not list**, an hour
after it was written. Set `storage.orphan_sweep_enabled = false` first to keep
it.
