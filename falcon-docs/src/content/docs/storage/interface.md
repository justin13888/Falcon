---
title: "Storage interface"
status: draft
---

**Owns:** `falcon-storage/src/storage.rs`, `falcon-storage/src/error.rs`, `falcon-storage/src/disk.rs`
**Related:** [backends.md](backends.md), [redundancy.md](redundancy.md), [encryption.md](encryption.md), [../db/schema.md](../db/schema.md) (the `segments.storage_key` column joins to this namespace), [../stream/recording.md](../stream/recording.md) (the producer of keys), [../stream/hls.md](../stream/hls.md) and [../stream/retention.md](../stream/retention.md) (consumers).

## Purpose

`Storage` is the single abstraction through which every component reads and
writes segment bytes. It exists so the recorder, retention sweeper, and HLS
server are indifferent to whether bytes land on a local disk, S3, memory, an
encrypting decorator, or a redundant fan-out — all of which implement the
same trait. This document also owns the **global storage-key naming scheme**
that ties the object plane to the SQLite plane.

## Design

### `StorageKey`

A newtype over `String` (`storage.rs:17-19`), forward-slash separated,
validated at construction so a buggy caller can never traverse out of a
backend root. `StorageKey::new` rejects, in order (`storage.rs:24-51`):

| Input | Rejection reason (literal `reason` string) |
|---|---|
| empty string | `"empty"` |
| leading `/` | `"absolute keys are not allowed"` |
| contains `..` anywhere | `"key contains `..`"` |
| any NUL byte | `"NUL byte in key"` |

All rejections return `StorageError::InvalidKey { key, reason }`. Accessors:
`as_str`, `into_string`, `Display`, `AsRef<str>`, and `TryFrom<&str>` /
`TryFrom<String>` (`storage.rs:53-90`). Serde is `#[serde(transparent)]`.
Keys are `Ord` — ordering is byte-lexicographic on the raw string, which the
list contract below relies on.

### `ObjectMetadata` and `ContentType`

`ObjectMetadata` (`storage.rs:93-99`): `key: StorageKey`, `size: u64`,
`last_modified: Option<Timestamp>`, `content_type: Option<String>`.

`ContentType` is an owned one-shot tag attached on `put` — owned (not
`&'static str`) so the trait stays object-safe and auto-mockable
(`storage.rs:101-105`). Constructors pin the exact media types
(`storage.rs:112-123`):

| Constructor | Value |
|---|---|
| `ContentType::video_mp4()` | `video/mp4` |
| `ContentType::video_fragmented_mp4()` | `video/iso.segment` |
| `ContentType::octet_stream()` | `application/octet-stream` |
| `ContentType::new(s)` | arbitrary |

Backends **may** persist the content type: S3 does, the filesystem backend
does not (`storage.rs:101-103`) — so `head(...).content_type` is `None` on
the fs backend and callers must not depend on it round-tripping.

### The `Storage` trait

`storage.rs:136-169`. `Send + Sync + 'static`, `mockall::automock` under the
`mocks` feature. Implementors are cheap to clone (`Arc`-wrapped internals)
so one handle is shared by recorder, sweeper, and HLS server.

| Method | Contract |
|---|---|
| `name() -> &str` | Stable label for metrics and error messages. |
| `put(key, body, content_type)` | Upload whole object. On `Ok(())` the caller assumes the object is **durable**; backends may use atomic temp-rename writes (`storage.rs:143-149`). |
| `get(key)` | Read the whole object; `StorageError::NotFound` if absent. |
| `delete(key)` | **Idempotent**: deleting a non-existent key returns `Ok(())` (`storage.rs:155-156`). |
| `head(key)` | `Ok(Some(metadata))` or `Ok(None)` if absent — absence is not an error (`storage.rs:159`). |
| `list(prefix, after, limit)` | Keyset pagination, contract below. |

### `list` pagination contract

`list(prefix, after, limit)` returns objects whose key starts with `prefix`,
**strictly greater than** `after` when given (after-exclusive,
`storage.rs:163-165`), **sorted ascending by key** (byte-lexicographic
`StorageKey` order), at most `limit` entries. A caller pages by passing the
last returned key as the next call's `after`; an empty result means the
listing is exhausted. Because the ordering is total and stable, pages never
overlap and never skip a key that existed for the whole traversal.

### The global key naming scheme

This document owns the key layout; the recorder produces it and HLS,
retention, and the DB consume it. Pinned from the producer:

```
cameras/{camera_id}/segments/recording-{recording_id}/init.m4s
cameras/{camera_id}/segments/recording-{recording_id}/chunk-{sequence:08}.chunk
```

- Prefix `cameras/{camera_id}/segments` is `RecorderConfig::key_prefix`'s
  default (`falcon-record/src/recorder.rs`).
- A **chunk** (adr/0008) is the concatenation of about a minute of
  fragments, one per segment; `{sequence}` is its first segment's. Its key
  is built in `falcon-record/src/chunking.rs`. Legacy one-segment objects
  (`seg-{sequence:08}.m4s`) became one-fragment chunks in migration 0010.
- `{camera_id}` and `{recording_id}` are UUIDv7s rendered in canonical
  hyphenated lowercase; `{sequence}` is zero-padded to 8 digits so
  lexicographic key order equals numeric sequence order within a recording
  (this is what makes the `list` ordering contract useful).
- The full chunk key is also: the `chunks.storage_key` primary key and every
  fragment's `segments.storage_key` (each fragment is placed by its
  `byte_offset`, [../db/schema.md](../db/schema.md)), and the join key
  between the SQLite and object planes ([architecture.md](../architecture.md)).
  With encryption on, each fragment is sealed alone with `"{key}#{offset}"`
  as associated data ([encryption.md](encryption.md)); an init segment with
  its key.
- `get_range` reads one fragment of a sealed chunk without reading the
  chunk; `ChunkStore` (`falcon-storage/src/chunk.rs`) holds open chunks in
  the local spool (`storage.spool_dir`) and uploads each whole when sealed.

### Error taxonomy

`StorageError` (`error.rs:8-42`):

| Variant | Meaning / fields |
|---|---|
| `NotFound { key }` | Object absent (from `get`; `head` returns `None` instead). |
| `InvalidKey { key, reason }` | `StorageKey::new` rejection. |
| `Backend { backend, source: BackendError }` | A single backend failed; `backend` is its `name()`. |
| `AllBackendsFailed { key, tried, last }` | Redundant put exhausted every backend ([redundancy.md](redundancy.md)). |
| `BudgetExhausted { key, budget, elapsed }` | Redundant put ran out of wall-clock budget. |
| `StoreRefused { store, cause }` | The store does not match the database; nothing is written to it or deleted from it ([identity.md](identity.md)). |
| `StoreUnverified { store, detail }` | The store's identity could not be checked yet. |
| `Ledger(String)` | The database's record of its stores failed. |
| `Encryption(EncryptionError)` | `#[from]` — seal/open/vault failure. |
| `Config(falcon_core::ConfigError)` | `#[from]` — construction from bad config. |

`EncryptionError` (`error.rs:45-57`): `KeyVault(String)`,
`InvalidKeyLength { got }` (expected 32 bytes), `SealFailed`, `OpenFailed`
(authenticated decryption rejected the input), `PayloadTooShort { got, need }`,
`UnknownFormat(u8)`, `KeyStore(String)`, `UnknownDek(id)`,
`WrongScope { dek, sealed_for, expected }` (a payload read for another
camera or scope than its data key's), `ForeignKek { dek, wrapped_under, configured }` (a replaced master key not
yet rotated to), `SameKek(id)`, and the credential decode errors
([encryption.md](encryption.md)).

`BackendError` (`error.rs:60-68`): `Io(std::io::Error)`,
`OpenDal(opendal::Error)`, `KeyVault(String)`.

### Media conditions (ENOSPC / EROFS)

`MediaCondition::{Full, ReadOnly}` (`error.rs`) names the two degradation
modes a full or failing local disk presents. `BackendError::media_condition`
(and the `StorageError` delegator) classifies by walking the error source
chain for an `io::Error` whose kind is `StorageFull`/`ReadOnlyFilesystem`
(raw errnos 28/30 as fallback) — so `io::Error`s wrapped by opendal are
recognized too. The write path classifies in exactly one place —
`OpendalStorage::map_put_err` ([backends.md](backends.md)); every storage
composition bottoms out there — emitting
`falcon_storage_media_condition_total{backend, condition ∈ {full,
read_only}}` plus a `warn!`. Stable label values come from
`MediaCondition::as_str`. Behavior on such an error is unchanged (the
supervisor's retry/backoff applies); the counter and readiness (below) are
the operator signal.

### Disk monitoring (`disk.rs`)

`DiskMonitor` samples `statvfs` (via `rustix` — safe syscall wrapper; the
workspace forbids `unsafe`) for every configured **filesystem** backend
root; S3/memory backends have no local medium to watch. Construction takes
an initial sample; the composition root re-samples every 60 s from the
supervised `disk-monitor` task, on `spawn_blocking` because a dying disk is
exactly when `statvfs` may stall ([../server/wiring.md](../server/wiring.md)).
A root that does not exist yet (backends create directories lazily) is
sampled at its nearest existing ancestor — the same filesystem it will be
created on.

Each sample publishes `falcon_storage_disk_available_bytes{root}` and
`falcon_storage_disk_used_ratio{root}`
([../core/observability.md](../core/observability.md)); the gauges are the
alert channel, and `/readyz` never checks disk (adr/0076). `check()` is
`Err` when any root is below `storage.disk_min_free_bytes`
([../configuration.md](../configuration.md), default 1 GiB) or could not be
sampled.

The monitor never blocks or fails a write itself. The retention sweeper's
eviction ([../stream/retention.md](../stream/retention.md)), which frees
space so recording survives, sees one root of it, the primary backend's,
through the `DiskPressure` trait (`DiskMonitor::pressure(root)`):
deleting footage need free nothing on a fallback, and a replica's copy is
not worth the original.
`free_bytes()` is that root's latest sample, `None` if it failed;
`resample()` takes a fresh one;
and `evicts_below(bytes)` is told the free space eviction keeps, which moves
with the cameras' write rate and which `watermark_bytes()` then reports to
the health API. The trait lets eviction tests drive a simulated disk. An
object store reports no free space; `storage.store_quota_bytes` stands in for
it (adr/0066).

## Decisions

- **D1 — Validate keys at construction, not per-backend.** `StorageKey` is
  the only way to name an object, so path-traversal defenses (`..`, leading
  `/`, NUL) live in one place and every backend gets them for free.
  Rejected: per-backend sanitization (easy to miss one).
- **D2 — Owned `ContentType`, advisory only.** An owned struct keeps the
  trait object-safe and `automock`-able (`storage.rs:101-105`); persistence
  is best-effort per backend, and the authoritative content type lives in
  `segments.content_type` in SQLite, not in the object store.
- **D3 — Idempotent delete.** The retention sweeper retries failed passes;
  a delete that errors on an already-gone key would turn crash recovery into
  a permanent error loop.
- **D4 — Keyset (after-exclusive) pagination, not continuation tokens.**
  Keys are already totally ordered strings; an opaque token would add
  backend-specific state for no benefit. Rejected: offset pagination
  (unstable under concurrent writes).
- **D5 — This document owns the key naming scheme.** The scheme is a
  cross-component contract (recorder writes it, HLS reverse-engineers it,
  the DB uniques on it, encryption authenticates it), so it is pinned once
  here and referenced everywhere else.
- **D6 — The key naming scheme above is frozen as layout v1.** It is an
  on-disk format: keys are baked into `segments.storage_key` rows, are the
  AEAD associated data ([encryption.md](encryption.md) D3 — an object
  cannot even be *renamed* to a new scheme without re-encryption), and
  live in operator backups. Any future layout change therefore ships as a
  new versioned prefix (`v2/…`) written by new code plus a migration tool
  that re-encrypts and re-keys old objects — never an in-place rename.
  The 8-digit `{sequence}` field is sufficient by construction: at the
  minimum 1 s segment duration a single recording would need ~3.2 years of
  unbroken connection to overflow, while recordings are bounded by
  reconnects (one recording per connection attempt,
  [../stream/recording.md](../stream/recording.md) A2).

## Assumptions

- **A1** — Backends honor put-durability: `Ok(())` means the bytes survive a
  process crash (memory backend exempt by design — test/dev only).
- **A2** — Keys are produced only from the naming scheme plus UUIDs and
  zero-padded integers, so byte-lexicographic order is also chronological
  order within a recording.
- **A3** — Objects are small (a few seconds of video each); whole-object
  `get`/`put` suffices and no range-read API is needed.

## Current deviations

None.
