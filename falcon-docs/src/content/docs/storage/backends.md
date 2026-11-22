---
title: "Storage backends (opendal)"
status: draft
---

**Owns:** `falcon-storage/src/backend.rs`
**Related:** [interface.md](interface.md) (the trait being implemented), [redundancy.md](redundancy.md) and [encryption.md](encryption.md) (decorators composed over these backends), [../configuration.md](../configuration.md) (`StorageBackendConfig`).

## Purpose

`OpendalStorage` is the single concrete `Storage` implementation, wrapping an
`opendal::Operator` so filesystem, S3-compatible, and in-memory backends are
one struct with three constructors rather than three hand-rolled clients.
Everything else in the storage stack (encryption, redundancy) is a decorator
over instances of this type.

## Design

### Struct and backend names

`OpendalStorage { name: String, op: Operator, fsync_root: Option<PathBuf> }`
(`backend.rs:19-30`; `fsync_root` is set only by the durable filesystem
variant below). The `name` is the stable metrics/error label returned by
`Storage::name()`:

| Constructor | opendal service | `name()` value | Notes |
|---|---|---|---|
| `filesystem(root)` (`backend.rs:44-77`) | `Fs` rooted at `root` | `fs:{root}` | Directory auto-created on first write. The root **must be valid UTF-8**: opendal's `Fs` root is a `String`, so a non-UTF-8 root cannot be represented faithfully and would make the write path diverge from the durable variant's fsync path. Non-UTF-8 roots are rejected loudly at construction (`StorageError::Backend`), so both paths always derive from the same canonical representation. |
| `memory()` (`backend.rs:85-100`) | `Memory` | `memory` | Tests and the `dev-noauth` server only; data lost on exit. |
| `s3(bucket, region, prefix, endpoint, access_key_id, secret_key)` (`backend.rs:102-134`) | `S3` with `root = prefix` | `s3:{bucket}` | `endpoint`, `access_key_id`, `secret_key` applied only when `Some`. |

`Debug` prints only the name, never credentials (`backend.rs:254-260`).

### `from_config` and secret resolution

`from_config(cfg: &StorageBackendConfig, secret_key_resolver: &dyn Fn(&str)
-> Option<String>, fsync_on_write: bool)` (`backend.rs`) maps the three
config variants to the constructors; `fsync_on_write` (from
`storage.fsync_on_write`) selects `filesystem_durable` over `filesystem`
and is ignored by memory/S3 (S3 durability is the service's contract,
memory has no medium). For S3, the config carries only an **env-var name**
(`secret_key_env`); the secret itself is produced by the caller-supplied
resolver closure, so this crate never decides where
secrets come from and the secret never appears in serialized config
(`falcon-core/src/config.rs:183-194`).

### Durable filesystem writes (`filesystem_durable`)

`filesystem(root)` keeps today's no-sync behavior (tests, opt-out);
`filesystem_durable(root)` records the root and, after `writer.close()`
succeeds, `put` runs a `spawn_blocking` durability step: `sync_all` on the
written file, then on its parent directory — without the directory sync a
power loss can leave a fully-synced file with no dirent. Duration rides
`histogram!("falcon_storage_fsync_seconds", backend)`; fsync errors map
through the same media-condition classifier as write errors (ENOSPC/EROFS
counted + logged). Cost: one fsync pair per segment (~every 2 s per
camera) — negligible against video write bandwidth.

### Method mapping

| Method | Implementation | Error/edge behavior |
|---|---|---|
| `put` | `writer_with(key).content_type(ct)` then `write` + `close` (`backend.rs:268-287`) | Content type persisted where the service supports it (S3 yes, fs no). |
| `get` | `op.read` (`backend.rs:289-298`) | opendal `NotFound` → `StorageError::NotFound { key }` (`backend.rs:293-295`); everything else → `StorageError::Backend`. |
| `delete` | `op.delete` (`backend.rs:300-306`) | opendal delete is idempotent, satisfying the trait contract. |
| `head` | `op.stat` (`backend.rs:308-326`) | opendal `NotFound` → `Ok(None)` (`backend.rs:323`); never a `NotFound` error. |
| `list` | lister + filter + sort, below | |

All non-NotFound failures funnel through one helper that wraps the error as
`StorageError::Backend { backend: self.name, source: BackendError::OpenDal }`.

**Timestamp conversion:** `head` and `list` convert opendal's `last_modified`
(a jiff 0.2 timestamp) to a jiff 1 `Timestamp` by seconds and nanoseconds
(`to_timestamp`). The two share one range, so this cannot fail in practice;
an unrepresentable mtime would surface as `None`, "age unknown", rather
than an error.

### `list`: target algorithm

The listing must satisfy the [interface.md](interface.md) contract: results
under `prefix`, strictly after `after`, **globally sorted ascending**, at
most `limit`. opendal does not document a cross-service entry ordering (the
fs lister yields directory-iteration order), so the design does not rely on
native order. Target algorithm:

1. Open the lister with `recursive(true)` — S3-style prefix semantics on
   every service: all objects *under* the prefix are yielded however deep
   (the fs lister is otherwise immediate-children only; the orphan sweep's
   `cameras/` walk relies on this). opendal returns only what the listing
   response carries: the fs and s3 listers report length and mtime, while
   an entry of unknown mode (the memory lister's) is stat'ed for them. No
   lister reports a content type.
2. Drain the lister **completely**, keeping entries that: are not
   "directories" (paths ending `/`, `backend.rs:362-365`), are `> after`
   when `after` is set (`backend.rs:357-361`), and parse as a valid
   `StorageKey` (invalid entries are skipped, `backend.rs:366-369`).
3. Sort the survivors ascending by key, then truncate to `limit`.

Draining before truncating is what makes cross-page ordering correct; the
cost is bounded because callers list either narrow prefixes (a single
recording directory) or, for the orphan sweep's `cameras/` walk, page with
an explicit `after` cursor.

## Decisions

- **D1 — opendal as the sole backend integration.** One struct, one error
  path, three services; adding a backend (e.g. azblob) is a constructor, not
  a new `Storage` impl. Rejected: hand-written fs + aws-sdk clients (three
  divergent retry/error surfaces to maintain).
- **D2 — Backend names embed the root/bucket.** `fs:{root}` / `s3:{bucket}`
  make multi-backend metrics (`falcon_storage_put_total{backend=…}`, see
  [redundancy.md](redundancy.md)) and error messages self-identifying when a
  deployment runs two fs roots or two buckets.
- **D3 — Secrets resolved by closure, not by this crate.** Keeps env access
  at the composition root and lets tests inject secrets without touching the
  process environment.
- **D4 — `head` returns `Ok(None)` for absence, `get` returns `NotFound`.**
  Absence is an expected answer to a metadata probe but an error for a read;
  this mirrors the trait contract exactly.
- **D5 — List correctness over streaming.** Drain-then-sort-then-truncate
  (Design above) trades memory proportional to one prefix's entry count for
  a strict global-order guarantee. Rejected: trusting opendal native order
  (undocumented for fs); rejected: fixed over-fetch factor (still wrong for
  adversarial orderings).
- **D6 — An unrepresentable mtime is `None`.** Retention decisions are
  made from SQLite `started_at`, never from object mtimes, and the orphan
  sweep treats an unknown age as too young to delete, so `None` is the safe
  reading and avoids poisoning a whole listing over one bad stat.
- **D7 — Post-close direct fsync, on by default.** opendal's fs
  service exposes no fsync/sync-on-close capability, so durability is a
  direct `sync_all` on the final path after `close` — an NVR's reason to
  exist is footage that survives the power event that took the building
  down, so the default is `true` and `storage.fsync_on_write = false` is
  the explicit opt-out (flash-wear-sensitive installs — though
  [../operations/host-setup.md](../operations/host-setup.md) "Write budget"
  argues that on flash the right move is to relocate the segment store
  rather than to trade away the durability guarantee, since a segment fsync
  flushes megabytes and it is the metadata plane's small, frequent commits
  that consume endurance). Rejected: a custom
  non-opendal fs backend (duplicates a whole service for one syscall) and
  fsync-off-by-default (silent data-loss window as the shipped posture).

## Assumptions

- **A1** — opendal's per-service delete is idempotent (it is for fs, s3,
  memory), so the trait's idempotent-delete contract needs no extra work.
- **A2** — Listed prefixes are narrow (one camera's recording directory),
  so draining a full prefix listing into memory is cheap.
- **A3** — The memory backend is never used for production data.
- **A4** — The opendal fs service writes the final path directly (no
  `atomic_write_dir` is configured), so `sync_all` on `root.join(key)`
  after `close` targets the bytes just written. An opendal upgrade that
  changes this must revisit `fsync_object`.

## Current deviations

None.
